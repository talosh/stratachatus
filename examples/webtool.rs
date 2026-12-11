//! Run a built-in web tool directly, with the [web]/[research] settings from
//! ~/.config/llama-chat/config.toml:
//!   cargo run --example webtool -- web_search '{"query":"ratatui"}'
//!   cargo run --example webtool -- web_fetch '{"url":"https://example.com"}'
//!   cargo run --example webtool -- research '{"question":"...","backend":"codex"}'

use stratachatus::config::settings::AppConfig;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let (Some(tool), Some(json)) = (args.next(), args.next()) else {
        anyhow::bail!("usage: webtool <web_search|web_fetch|research> '<json arguments>'");
    };
    let cfg_path = dirs::config_dir()
        .unwrap_or_default()
        .join("llama-chat/config.toml");
    let config = AppConfig::load(&cfg_path)?;
    let cache = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("llama-chat");
    stratachatus::web::init(config.web, config.research, cache);
    let t = std::time::Instant::now();
    let out = stratachatus::web::execute(&tool, &json).await;
    match out {
        Ok(s) => println!("{s}"),
        Err(e) => println!("ERROR: {e:#}"),
    }
    eprintln!("[{tool}: {:.1} s]", t.elapsed().as_secs_f64());
    Ok(())
}
