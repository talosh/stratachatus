pub mod mcp_config;
pub mod settings;
pub mod theme;

/// `~/.config/chatus/<name>` as messages show it.
pub fn shown(name: &str) -> String {
    let Some(dir) = dirs::config_dir() else {
        return format!("~/.config/chatus/{name}");
    };
    let path = dir.join("chatus").join(name);
    match dirs::home_dir().and_then(|h| path.strip_prefix(h).ok().map(|p| p.to_path_buf())) {
        Some(p) => format!("~/{}", p.display()),
        None => path.display().to_string(),
    }
}
