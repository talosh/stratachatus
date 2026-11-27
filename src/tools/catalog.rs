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
        if name == USE_TOOL || name == TOOL_INFO {
            return Err(format!("use_tool cannot call {name}; call it directly"));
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

fn meta_definitions(deferred: &[ToolDefinition]) -> Vec<ToolDefinition> {
    let names: Vec<&str> = deferred.iter().map(|d| d.function.name.as_str()).collect();
    let listing: String = deferred
        .iter()
        .map(|d| {
            format!(
                "\n- {}: {}",
                d.function.name,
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
                    "Show the parameters of a tool not listed above; then call it with \
                     use_tool. Available:{listing}"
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
                description: "Call a tool listed under tool_info.".into(),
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
            info.contains("- research: Hand a hard question to an agent"),
            "{info}"
        );
        assert!(info.contains("- mcp_web_x: MCP tool"));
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
        assert!(c.unwrap_use_tool(&call("use_tool", "garbage")).is_err());
    }
}
