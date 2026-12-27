//! Work that others wait for must end with an answer. A task that panics is
//! gone without a word: whoever waits for its event waits forever (on 27 Dec
//! 2026 a `web_fetch` crashed, and the loop stood still for over an hour).
//! [`caught`] turns a panic into an error, and [`record`] keeps what happened
//! in `~/.cache/chatus/panics.log`, since the screen cannot show it.

use std::io::Write;
use std::panic::{AssertUnwindSafe, PanicHookInfo};
use std::path::PathBuf;

use futures::FutureExt;

/// The log stops growing here.
const MAX_LOG: u64 = 1_000_000;

/// `fut`'s result, or why it panicked.
pub async fn caught<T>(fut: impl Future<Output = T>) -> Result<T, String> {
    AssertUnwindSafe(fut)
        .catch_unwind()
        .await
        .map_err(|p| format!("internal error in chatus: {}", reason(&*p)))
}

fn reason(payload: &(dyn std::any::Any + Send)) -> String {
    let text = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("unknown");
    crate::web::clip(text, 200)
}

pub fn log_path() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("chatus").join("panics.log"))
}

/// From the panic hook: one line in the log.
pub fn record(info: &PanicHookInfo) {
    // Tests panic on purpose.
    if cfg!(test) {
        return;
    }
    let Some(path) = log_path() else { return };
    let _ = path.parent().map(std::fs::create_dir_all);
    if path.metadata().is_ok_and(|m| m.len() > MAX_LOG) {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            f,
            "{} chatus {} pid {} at {}: {}",
            chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            info.location().map(ToString::to_string).unwrap_or_default(),
            reason(info.payload()).replace('\n', " "),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_becomes_an_error() {
        assert_eq!(caught(async { 5 }).await, Ok(5));
        let e = caught(async {
            tokio::task::yield_now().await;
            let s = "aé";
            &s[..2] == "a"
        })
        .await
        .unwrap_err();
        assert!(e.starts_with("internal error in chatus: "), "{e}");
    }
}
