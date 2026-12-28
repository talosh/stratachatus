use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Deserialize, Clone, Default)]
pub struct McpConfig {
    #[serde(default, rename = "mcpServers")]
    pub mcp_servers: HashMap<String, McpServerEntry>,
}

/// One server in mcp.json. Key names follow Claude Code / Qwen Code, so a
/// block from ~/.qwen/settings.json can be pasted unchanged (unknown keys
/// are ignored).
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct McpServerEntry {
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub url: Option<String>,
    pub transport: Option<String>,
    /// Extra environment for a stdio server.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Working directory for a stdio server.
    pub cwd: Option<String>,
    /// Extra HTTP headers (e.g. Authorization) for url servers.
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Per-request timeout in milliseconds (default 60000).
    pub timeout: Option<u64>,
    /// Only these tools (server-side names).
    pub include_tools: Option<Vec<String>>,
    /// All tools except these.
    #[serde(default)]
    pub exclude_tools: Vec<String>,
    /// Run this server's tools without asking.
    #[serde(default)]
    pub trust: bool,
    /// Send this server's tools in full instead of deferring them.
    #[serde(default)]
    pub always_load_tools: bool,
    #[serde(default)]
    pub disabled: bool,
}

impl McpServerEntry {
    pub fn detected_transport(&self) -> &str {
        if let Some(ref t) = self.transport {
            return t.as_str();
        }
        if self.command.is_some() {
            return "stdio";
        }
        if self.url.is_some() {
            return "streamable-http";
        }
        "unknown"
    }
}

impl McpServerEntry {
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout.unwrap_or(60_000).max(1_000))
    }

    /// Whether a server-side tool name passes include/exclude.
    pub fn wants_tool(&self, tool: &str) -> bool {
        self.include_tools
            .as_ref()
            .is_none_or(|inc| inc.iter().any(|t| t == tool))
            && !self.exclude_tools.iter().any(|t| t == tool)
    }
}

impl McpConfig {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        if path.exists() {
            use anyhow::Context;
            let contents = std::fs::read_to_string(path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            serde_json::from_str(&contents)
                .with_context(|| format!("{} has a mistake", path.display()))
        } else {
            Ok(Self::default())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mcp_json() {
        let json = r#"{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/home/user"]
    },
    "remote-db": {
      "url": "http://mcp-server.internal:3001/sse"
    },
    "explicit": {
      "url": "http://example.com/mcp",
      "transport": "sse"
    }
  }
}"#;
        let config: McpConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.mcp_servers.len(), 3);

        let fs = &config.mcp_servers["filesystem"];
        assert_eq!(fs.detected_transport(), "stdio");
        assert_eq!(fs.command.as_deref(), Some("npx"));

        let remote = &config.mcp_servers["remote-db"];
        assert_eq!(remote.detected_transport(), "streamable-http");

        let explicit = &config.mcp_servers["explicit"];
        assert_eq!(explicit.detected_transport(), "sse");
    }

    #[test]
    fn qwen_block_parses() {
        let json = r#"{"mcpServers": {"searxng": {
            "command": "/usr/bin/node", "args": ["/x/cli.js"],
            "env": {"SEARXNG_URL": "http://127.0.0.1:8888"},
            "timeout": 30000, "includeTools": ["searxng_web_search", "web_url_read"],
            "alwaysLoadTools": true, "trust": true, "unknownKey": 1}}}"#;
        let c: McpConfig = serde_json::from_str(json).unwrap();
        let e = &c.mcp_servers["searxng"];
        assert_eq!(e.env["SEARXNG_URL"], "http://127.0.0.1:8888");
        assert_eq!(e.timeout().as_secs(), 30);
        assert!(e.always_load_tools && e.trust && !e.disabled);
        assert!(e.wants_tool("web_url_read"));
        assert!(!e.wants_tool("searxng_instance_info"));
        let ex = McpServerEntry {
            exclude_tools: vec!["b".into()],
            ..Default::default()
        };
        assert!(ex.wants_tool("a") && !ex.wants_tool("b"));
    }

    #[test]
    fn empty_json_is_ok() {
        let config: McpConfig = serde_json::from_str("{}").unwrap();
        assert!(config.mcp_servers.is_empty());
    }

    #[test]
    fn load_nonexistent_path_returns_empty() {
        let path = std::path::Path::new("/tmp/chatus-test-mcp-nonexistent.json");
        let config = McpConfig::load(path).unwrap();
        assert!(config.mcp_servers.is_empty());
    }

    #[test]
    fn load_valid_file() {
        let dir = std::env::temp_dir().join("chatus-test-mcp-load");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mcp.json");
        std::fs::write(&path, r#"{"mcpServers": {"test": {"command": "echo"}}}"#).unwrap();

        let config = McpConfig::load(&path).unwrap();
        assert_eq!(config.mcp_servers.len(), 1);
        assert_eq!(config.mcp_servers["test"].command.as_deref(), Some("echo"));

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn detected_transport_with_explicit_override() {
        let entry = McpServerEntry {
            command: Some("npx".into()),
            args: None,
            url: Some("http://example.com".into()),
            transport: Some("sse".into()),
            ..Default::default()
        };
        // Explicit transport overrides auto-detection
        assert_eq!(entry.detected_transport(), "sse");
    }

    #[test]
    fn detected_transport_command_is_stdio() {
        let entry = McpServerEntry {
            command: Some("npx".into()),
            args: Some(vec!["-y".into(), "server".into()]),
            url: None,
            transport: None,
            ..Default::default()
        };
        assert_eq!(entry.detected_transport(), "stdio");
    }

    #[test]
    fn detected_transport_url_is_streamable_http() {
        let entry = McpServerEntry {
            command: None,
            args: None,
            url: Some("http://example.com/mcp".into()),
            transport: None,
            ..Default::default()
        };
        assert_eq!(entry.detected_transport(), "streamable-http");
    }

    #[test]
    fn detected_transport_nothing_is_unknown() {
        let entry = McpServerEntry {
            command: None,
            args: None,
            url: None,
            transport: None,
            ..Default::default()
        };
        assert_eq!(entry.detected_transport(), "unknown");
    }
}
