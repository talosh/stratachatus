//! The tool list sent to the model: core tools in full, the rest deferred
//! behind two meta tools:
//!   tool_info(name)            full definition of a deferred tool
//!   use_tool(name, arguments)  call a deferred tool
//! Strata (and Qwen-style models) only call tools present in the request's
//! `tools` array, and that array is part of the cached prompt prefix, so
//! deferred tools are reached through `use_tool` instead of being added to
//! the array mid-session.

use std::collections::HashSet;

use serde_json::json;

use crate::api::types::{FunctionCall, FunctionDefinition, ToolCall, ToolDefinition};

pub const TOOL_INFO: &str = "tool_info";
pub const USE_TOOL: &str = "use_tool";

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub core: Vec<ToolDefinition>,
    pub deferred: Vec<ToolDefinition>,
}

impl Catalog {
    /// Split `all` (already in a stable order) into core and deferred.
    pub fn new(all: Vec<ToolDefinition>, is_deferred: impl Fn(&str) -> bool) -> Self {
        let (deferred, core) = all
            .into_iter()
            .partition(|d: &ToolDefinition| is_deferred(&d.function.name));
        Self { core, deferred }
    }

    /// What goes into the request's `tools`.
    pub fn request_tools(&self) -> Vec<ToolDefinition> {
        let mut v = self.core.clone();
        if !self.deferred.is_empty() {
            v.extend(meta_definitions(&self.deferred));
        }
        v
    }

    pub fn find(&self, name: &str) -> Option<&ToolDefinition> {
        self.deferred
            .iter()
            .chain(self.core.iter())
            .find(|d| d.function.name == name)
    }

    /// Result of `tool_info`.
    pub fn info(&self, arguments: &str) -> (String, bool) {
        let name = serde_json::from_str::<serde_json::Value>(arguments)
            .ok()
            .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(String::from))
            .unwrap_or_default();
        match self.find(&name) {
            Some(d) => (
                format!(
                    "{}\n\n{}\nParameters (JSON Schema): {}\n\nCall it with use_tool(name=\"{}\", \
                     arguments={{...}}).",
                    d.function.name, d.function.description, d.function.parameters, d.function.name
                ),
                true,
            ),
            None => (
                format!(
                    "No tool named '{name}'. Deferred tools: {}",
                    self.deferred_names().join(", ")
                ),
                false,
            ),
        }
    }

    pub fn deferred_names(&self) -> Vec<String> {
        self.deferred
            .iter()
            .map(|d| d.function.name.clone())
            .collect()
    }

    /// Turn a `use_tool` call into the call it wraps (same id). Ok(None):
    /// not a use_tool call.
    pub fn unwrap_use_tool(&self, tc: &ToolCall) -> Result<Option<ToolCall>, String> {
        if tc.function.name != USE_TOOL {
            return Ok(None);
        }
        let v: serde_json::Value = serde_json::from_str(&tc.function.arguments)
            .map_err(|e| format!("use_tool: invalid arguments ({e})"))?;
        let name = v
            .get("name")
            .and_then(|n| n.as_str())
            .ok_or("use_tool: missing \"name\"")?;
        if name == TOOL_INFO {
            // tool_info wrapped in use_tool: the intent is clear, so answer it
            // instead of refusing (a model talked itself out of retrying).
            let target = match v.get("arguments") {
                Some(serde_json::Value::Object(a)) => a.get("name").cloned(),
                Some(serde_json::Value::String(s)) => Some(
                    serde_json::from_str::<serde_json::Value>(s)
                        .ok()
                        .and_then(|a| a.get("name").cloned())
                        .unwrap_or_else(|| json!(s)),
                ),
                _ => None,
            };
            return Ok(Some(ToolCall {
                id: tc.id.clone(),
                call_type: tc.call_type.clone(),
                function: FunctionCall {
                    name: TOOL_INFO.into(),
                    arguments: json!({"name": target.unwrap_or_default()}).to_string(),
                },
            }));
        }
        if name == USE_TOOL {
            return Err("use_tool cannot call itself: give the deferred tool's name".into());
        }
        if self.find(name).is_none() {
            return Err(format!(
                "use_tool: no tool named '{name}'. Deferred tools: {}",
                self.deferred_names().join(", ")
            ));
        }
        // Models sometimes send the arguments as a JSON string.
        let args = match v.get("arguments") {
            None | Some(serde_json::Value::Null) => "{}".to_string(),
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        Ok(Some(ToolCall {
            id: tc.id.clone(),
            call_type: tc.call_type.clone(),
            function: FunctionCall {
                name: name.to_string(),
                arguments: args,
            },
        }))
    }
}

/// First sentence of a description, for the catalog line.
fn summary(desc: &str) -> String {
    let first = desc
        .split_inclusive(". ")
        .next()
        .unwrap_or(desc)
        .trim()
        .trim_end_matches('.');
    crate::web::clip(first, 70)
}

/// "(prompt, cwd?, sandbox?, timeout_secs?)": required parameters first, so
/// a model that skips tool_info still knows what to send.
fn signature(parameters: &serde_json::Value) -> String {
    const MAX: usize = 8;
    let props = parameters.get("properties").and_then(|p| p.as_object());
    let required: Vec<&str> = parameters
        .get("required")
        .and_then(|r| r.as_array())
        .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let mut names: Vec<String> = required
        .iter()
        .filter(|r| props.is_some_and(|p| p.contains_key(**r)))
        .map(|r| r.to_string())
        .collect();
    for k in props.into_iter().flat_map(|p| p.keys()) {
        if !required.contains(&k.as_str()) {
            names.push(format!("{k}?"));
        }
    }
    if names.len() > MAX {
        names.truncate(MAX);
        names.push("…".into());
    }
    format!("({})", names.join(", "))
}

fn meta_definitions(deferred: &[ToolDefinition]) -> Vec<ToolDefinition> {
    let names: Vec<&str> = deferred.iter().map(|d| d.function.name.as_str()).collect();
    let listing: String = deferred
        .iter()
        .map(|d| {
            format!(
                "\n- {}{}: {}",
                d.function.name,
                signature(&d.function.parameters),
                summary(&d.function.description)
            )
        })
        .collect();
    vec![
        ToolDefinition {
            tool_type: "function".into(),
            function: FunctionDefinition {
                name: TOOL_INFO.into(),
                description: format!(
                    "Call this tool directly, not through use_tool, to see the full \
                     parameters of a deferred tool listed below. Then call that tool with \
                     use_tool(name, arguments). Deferred tools (? marks optional \
                     parameters):{listing}"
                ),
                parameters: json!({
                    "type": "object",
                    "properties": {"name": {"type": "string", "enum": names}},
                    "required": ["name"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".into(),
            function: FunctionDefinition {
                name: USE_TOOL.into(),
                description: "Call a deferred tool (one listed in tool_info's description) \
                              with its arguments. Not for tool_info itself: call that directly."
                    .into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "enum": names},
                        "arguments": {"type": "object"}
                    },
                    "required": ["name", "arguments"]
                }),
            },
        },
    ]
}

/// Deferral rule from config.
pub fn deferral(
    deferred: &[String],
    defer_mcp: bool,
    mcp_always_loaded: &HashSet<String>,
) -> impl Fn(&str) -> bool {
    let set: HashSet<String> = deferred.iter().cloned().collect();
    let always = mcp_always_loaded.clone();
    move |name: &str| {
        if name.starts_with("mcp_") {
            defer_mcp && !always.contains(name)
        } else {
            set.contains(name)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(name: &str, desc: &str) -> ToolDefinition {
        ToolDefinition {
            tool_type: "function".into(),
            function: FunctionDefinition {
                name: name.into(),
                description: desc.into(),
                parameters: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
            },
        }
    }

    fn call(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    fn catalog() -> Catalog {
        let all = vec![
            def("shell", "Run a command."),
            def("research", "Hand a hard question to an agent. Slow."),
            def("mcp_web_x", "MCP tool."),
            def("mcp_kept_y", "Kept MCP tool."),
        ];
        let always: HashSet<String> = ["mcp_kept_y".to_string()].into();
        Catalog::new(all, deferral(&["research".into()], true, &always))
    }

    #[test]
    fn split_and_request_tools() {
        let c = catalog();
        let names: Vec<_> = c
            .request_tools()
            .into_iter()
            .map(|d| d.function.name)
            .collect();
        assert_eq!(names, ["shell", "mcp_kept_y", "tool_info", "use_tool"]);
        let info = &c.request_tools()[2].function.description;
        assert!(
            info.contains("- research(q?): Hand a hard question to an agent"),
            "{info}"
        );
        assert!(info.contains("- mcp_web_x(q?): MCP tool"));
    }

    #[test]
    fn signature_puts_required_parameters_first() {
        let p = json!({"type": "object", "required": ["prompt"], "properties": {
            "timeout_secs": {"type": "integer"}, "prompt": {"type": "string"},
            "sandbox": {"type": "string"}, "cwd": {"type": "string"}}});
        assert_eq!(signature(&p), "(prompt, cwd?, sandbox?, timeout_secs?)");
        assert_eq!(signature(&json!({"type": "object"})), "()");
    }

    #[test]
    fn no_meta_tools_without_deferred() {
        let c = Catalog::new(vec![def("shell", "x")], |_| false);
        assert_eq!(c.request_tools().len(), 1);
    }

    #[test]
    fn info_and_unwrap() {
        let c = catalog();
        let (text, ok) = c.info(r#"{"name":"research"}"#);
        assert!(
            ok && text.contains("Parameters (JSON Schema)")
                && text.contains("use_tool(name=\"research\"")
        );
        assert!(!c.info(r#"{"name":"nope"}"#).1);

        let inner = c
            .unwrap_use_tool(&call(
                "use_tool",
                r#"{"name":"research","arguments":{"q":"why"}}"#,
            ))
            .unwrap()
            .unwrap();
        assert_eq!(
            (inner.id.as_str(), inner.function.name.as_str()),
            ("c1", "research")
        );
        assert_eq!(inner.function.arguments, r#"{"q":"why"}"#);
        // Arguments given as a JSON string.
        let inner = c
            .unwrap_use_tool(&call(
                "use_tool",
                r#"{"name":"research","arguments":"{\"q\":\"s\"}"}"#,
            ))
            .unwrap()
            .unwrap();
        assert_eq!(inner.function.arguments, r#"{"q":"s"}"#);
        assert!(c.unwrap_use_tool(&call("shell", "{}")).unwrap().is_none());
        assert!(
            c.unwrap_use_tool(&call("use_tool", r#"{"name":"nope"}"#))
                .is_err()
        );
        assert!(
            c.unwrap_use_tool(&call("use_tool", r#"{"name":"use_tool"}"#))
                .is_err()
        );
        // tool_info wrapped in use_tool is answered as tool_info.
        for args in [
            r#"{"name":"tool_info","arguments":{"name":"research"}}"#,
            r#"{"name":"tool_info","arguments":"{\"name\":\"research\"}"}"#,
            r#"{"name":"tool_info","arguments":"research"}"#,
        ] {
            let inner = c.unwrap_use_tool(&call("use_tool", args)).unwrap().unwrap();
            assert_eq!(inner.function.name, "tool_info", "{args}");
            assert!(c.info(&inner.function.arguments).1, "{args}");
        }
        assert!(c.unwrap_use_tool(&call("use_tool", "garbage")).is_err());
    }
}
