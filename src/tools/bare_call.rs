//! A model that calls a deferred tool by its own name instead of through
//! `use_tool`. The server takes a call only for a tool the request declared,
//! so such a call arrives as the text of the reply and would never run.
//!
//! These calls can do anything the tool can, so the reading is strict: the
//! reply must end with complete calls, outside a code block, each naming
//! exactly one deferred tool. Anything else stays text.

use serde_json::{Map, Value};

use crate::api::types::{FunctionCall, ToolCall};
use crate::tools::catalog::{Catalog, USE_TOOL};

/// The text before the calls, and the calls as `use_tool` calls.
/// `own_name`: the name an MCP server gives an exposed tool.
pub fn read(
    catalog: &Catalog,
    reply: &str,
    own_name: impl Fn(&str) -> Option<String>,
    id: impl Fn(usize) -> String,
) -> Option<(String, Vec<ToolCall>)> {
    let from = reply.rfind("</think>").map_or(0, |i| i + "</think>".len());
    let start = from + reply[from..].find("<tool_call>")?;
    let before = &reply[..start];
    if before.matches("```").count() % 2 == 1 || before.ends_with('`') {
        return None;
    }
    let mut rest = reply[start..].trim();
    let mut calls = Vec::new();
    while !rest.is_empty() {
        let body = rest.strip_prefix("<tool_call>")?.trim_start();
        let body = body.strip_prefix("<function=")?;
        let (name, mut body) = body.split_once('>')?;
        let name = name.trim();
        let mut matching = catalog.deferred.iter().filter(|d| {
            d.function.name == name || own_name(&d.function.name).as_deref() == Some(name)
        });
        let tool = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        let mut arguments = Map::new();
        loop {
            body = body.trim_start();
            if let Some(after) = body.strip_prefix("</function>") {
                rest = after
                    .trim_start()
                    .strip_prefix("</tool_call>")?
                    .trim_start();
                break;
            }
            let (key, after) = body.strip_prefix("<parameter=")?.split_once('>')?;
            let (raw, after) = after.split_once("</parameter>")?;
            if raw.contains("<parameter=") || raw.contains("<tool_call>") {
                return None;
            }
            let raw = raw.strip_prefix('\n').unwrap_or(raw);
            let raw = raw.strip_suffix('\n').unwrap_or(raw);
            let key = key.trim();
            let kind = tool.function.parameters["properties"][key]["type"].as_str();
            let value = match (kind, serde_json::from_str::<Value>(raw.trim())) {
                (Some("string"), _) | (_, Err(_)) => Value::String(raw.to_string()),
                (_, Ok(v)) => v,
            };
            if arguments.insert(key.to_string(), value).is_some() {
                return None;
            }
            body = after;
        }
        calls.push(ToolCall {
            id: id(calls.len()),
            call_type: "function".into(),
            function: FunctionCall {
                name: USE_TOOL.into(),
                arguments: serde_json::json!({
                    "name": tool.function.name,
                    "arguments": arguments,
                })
                .to_string(),
            },
        });
    }
    (!calls.is_empty()).then(|| (before.trim_end().to_string(), calls))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::{FunctionDefinition, ToolDefinition};

    fn def(name: &str) -> ToolDefinition {
        ToolDefinition {
            tool_type: "function".into(),
            function: FunctionDefinition {
                name: name.into(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object", "properties": {
                    "depth": {"type": "integer"}, "symbol": {"type": "string"}}}),
            },
        }
    }

    fn run(reply: &str) -> Option<(String, Vec<ToolCall>)> {
        let catalog = Catalog {
            core: vec![def("shell")],
            deferred: vec![
                def("mcp_venue_get_book"),
                def("mcp_venue_get_portfolio"),
                def("mcp_venue_status"),
                def("mcp_other_status"),
                def("research"),
            ],
        };
        let own = |n: &str| {
            n.strip_prefix("mcp_venue_")
                .or_else(|| n.strip_prefix("mcp_other_"))
                .map(String::from)
        };
        read(&catalog, reply, own, |i| format!("id{i}"))
    }

    const BOOK: &str = "<tool_call>\n<function=get_book>\n<parameter=depth>\n8\n</parameter>\n<parameter=symbol>\nBTC/USDT\n</parameter>\n</function>\n</tool_call>";
    const PORTFOLIO: &str = "<tool_call>\n<function=get_portfolio>\n</function>\n</tool_call>";

    #[test]
    fn the_reply_as_it_was_reported() {
        let (text, calls) = run(&format!("Let me get live data.{BOOK}{PORTFOLIO}")).unwrap();
        assert_eq!(text, "Let me get live data.");
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|c| c.function.name == "use_tool"));
        let a: Value = serde_json::from_str(&calls[0].function.arguments).unwrap();
        assert_eq!(
            a,
            serde_json::json!({"name": "mcp_venue_get_book", "arguments": {"depth": 8, "symbol": "BTC/USDT"}})
        );
        assert_ne!(calls[0].id, calls[1].id);
    }

    #[test]
    fn the_exposed_name_works_too() {
        assert!(run("<tool_call><function=research></function></tool_call>").is_some());
    }

    #[test]
    fn a_string_parameter_stays_a_string() {
        let reply = BOOK.replace("BTC/USDT", "123");
        let a: Value = serde_json::from_str(&run(&reply).unwrap().1[0].function.arguments).unwrap();
        assert_eq!(a["arguments"]["symbol"], "123");
    }

    #[test]
    fn what_stays_text() {
        for reply in [
            "No calls here.".to_string(),
            format!("The call looks like this:{BOOK}\nand then you wait."),
            format!("Example:\n```\n{BOOK}"),
            format!("Write `{BOOK}"),
            format!("<think>{BOOK}</think>I will not."),
            BOOK.replace("</tool_call>", ""),
            BOOK.replace("</function>", ""),
            BOOK.replace("get_book", "place_everything"),
            BOOK.replace("get_book", "shell"),
            BOOK.replace("get_book", "status"),
            format!("{BOOK}{}", PORTFOLIO.replace("get_portfolio", "unknown")),
            BOOK.replace("symbol", "depth"),
        ] {
            assert!(run(&reply).is_none(), "{reply}");
        }
    }
}
