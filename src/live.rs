//! Live voice (branch `ikuri`): the connection to the speech service, which hears the room all the time. What the app
//! does with it is in `crate::app_live`.
//!
//! The service (`voxrs live`, see its src/hub.rs) sends one JSON object per line on `GET /events`. The microphone is
//! open exactly as long as this connection is.

use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::api::types::ChatRequest;
use crate::config::settings::ServerConfig;
use crate::event::AppEvent;

/// What the model is told once, as a system message, when the chat starts (`[live] note` replaces it).
pub const NOTE: &str = "Live voice is on: there is no `listen` tool and no listening loop. What people in the room say \
arrives by itself as user messages, in lines such as `[S1 en] Good evening.`: voice 1, speaking English. `S?2` is a \
voice that is not recognised yet; a line `[S?2 is S5]` says later who it was. The words come from speech recognition, \
so some may be misheard. You hear the room also while you speak. What you write is shown on the screen and is not \
read aloud: that is how you answer normally, a question asked aloud included. `speak` is a tool like any other, for \
when a voice is really useful, and only then: somebody asks to hear it (say, tell, read it out) or says they cannot \
see the screen; something must not be missed; a story or a poem. Do not speak working notes, long or technical \
answers, or the results of routine tasks. What you have spoken, do not write again. When people talk among themselves \
and not to you, or what you heard needs no answer, end your turn without writing or speaking. When a message ends with \
`[They are still talking.]`, the conversation goes on and more will follow: react at once if you are asked or have \
something to add, in one short sentence, or end your turn and listen on; not every remark needs an answer.";

/// Stands at the end of a message that was sent while people went on talking.
pub const MORE: &str = "[They are still talking.]";

#[derive(Debug, Clone, PartialEq)]
pub enum Ev {
    /// The microphone is open (connected) or closed.
    Mic(bool),
    /// Words that may still change.
    Open(String),
    /// Settled words, to be appended as they are.
    Phrase(String),
    /// A message is complete. `hush`: it was only "stop"; `more`: people are still talking.
    Turn {
        hush: bool,
        more: bool,
    },
    /// The own voice was interrupted and is silent already.
    Cut {
        hush: bool,
    },
    /// The own voice (or music) plays.
    Voice(bool),
    /// Level of the microphone, dB.
    Level(f32),
    Error(String),
    /// Words went into the model's context ahead of the message.
    Fed(Fed),
    /// whoever is to be greeted can hear now (`await_call`), not a word of the speech service
    Call,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Fed {
    Ok {
        ms: f64,
    },
    /// Another conversation is in the model's context.
    Foreign,
    Busy,
    /// Not with this conversation (pictures in it).
    Refused(String),
    /// The server cannot do it at all.
    Missing,
}

/// Wait until the one to greet can hear: `cmd` (a shell command) ends when they are there, then `Ev::Call` is sent. Dropped with the program, it takes the command with it.
pub async fn await_call(cmd: String, tx: UnboundedSender<AppEvent>) {
    let child = tokio::process::Command::new("sh")
        .args(["-c", &cmd])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await;
    if child.is_ok_and(|s| s.success()) {
        let _ = tx.send(AppEvent::Live(Ev::Call));
    }
}

#[derive(Default)]
pub struct Live {
    /// Switched on (`/live on`); the connection may still be missing.
    pub on: bool,
    pub mic: bool,
    pub open: String,
    /// The message being spoken: settled words.
    pub text: String,
    /// `text` is complete, but was only "stop": it goes along with the next message.
    pub closed: bool,
    pub voice: bool,
    pub level: f32,
    pub heard: Option<Instant>,
    pub cut: Option<Instant>,
    /// The next `send_user_text` is a spoken message.
    pub sending: bool,
    /// The turn in progress reacts to people who are still talking: it thinks only briefly.
    pub quick: bool,
    pub greeted: bool,
    /// Set when the listener is not there yet (`IKURI_GREET_WAIT`, `ikuri remote`): the greeting waits for this command to end.
    pub greet_wait: Option<String>,
    pub feeding: bool,
    pub again: bool,
    pub foreign: bool,
    pub no_pictures: bool,
    pub no_feed: bool,
    pub fed: usize,
    pub fed_ms: f64,
    pub error: String,
    pub task: Option<tokio::task::JoinHandle<()>>,
}

impl Live {
    /// Somebody is talking, or has just finished.
    pub fn talking(&self) -> bool {
        self.on
            && (!self.open.is_empty()
                || (!self.text.is_empty() && !self.closed)
                || self
                    .heard
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(3)))
    }

    /// What is not sent yet, for the screen.
    pub fn pending(&self) -> Option<String> {
        let mut s = self.text.clone();
        if !self.open.is_empty() {
            if !s.is_empty() {
                s.push('\n');
            }
            s += &self.open;
            s += " …";
        }
        (!s.is_empty()).then_some(s)
    }

    /// "● mic ▃" for the line under the input.
    pub fn badge(&self) -> Option<(String, bool)> {
        if !self.on {
            return None;
        }
        if !self.mic {
            return Some(("○ mic not connected".into(), false));
        }
        let bars = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        // -60 dB (a quiet room) to -18 dB (loud speech)
        let i = ((self.level + 60.0) / 6.0).clamp(0.0, 7.0) as usize;
        let voice = if self.voice { " speaking" } else { "" };
        Some((format!("● mic {}{voice}", bars[i]), true))
    }
}

pub fn parse(line: &str) -> Option<Ev> {
    let v: Value = serde_json::from_str(line).ok()?;
    let text = || v["text"].as_str().unwrap_or("").to_string();
    let on = v["on"].as_bool().unwrap_or(false);
    let hush = v["hush"].as_bool().unwrap_or(false);
    Some(match v["ev"].as_str()? {
        "mic" => Ev::Mic(on),
        "open" => Ev::Open(text()),
        "phrase" => Ev::Phrase(text()),
        "turn" => Ev::Turn {
            hush,
            more: v["more"].as_bool().unwrap_or(false),
        },
        "cut" => Ev::Cut { hush },
        "voice" => Ev::Voice(on),
        "tick" => Ev::Level(v["level"].as_f64().unwrap_or(-100.0) as f32),
        "error" => Ev::Error(text()),
        _ => return None,
    })
}

/// Stay connected until the task is dropped: the microphone is open meanwhile.
pub async fn connect(url: String, tx: UnboundedSender<AppEvent>) {
    let http = reqwest::Client::new();
    let send = |e: Ev| tx.send(AppEvent::Live(e)).is_ok();
    let mut told = String::new();
    loop {
        let why = match http.get(format!("{url}/events")).send().await {
            Ok(r) if r.status().is_success() => {
                told.clear();
                let mut s = r.bytes_stream();
                let mut buf: Vec<u8> = Vec::new();
                while let Some(Ok(c)) = s.next().await {
                    buf.extend_from_slice(&c);
                    while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = buf.drain(..=i).collect();
                        if let Some(e) = parse(&String::from_utf8_lossy(&line))
                            && !send(e)
                        {
                            return;
                        }
                    }
                }
                "the speech service ended the connection".to_string()
            }
            Ok(r) if r.status().as_u16() == 409 => {
                "another ikuri has the microphone; trying again".to_string()
            }
            Ok(r) => format!("{url}: {}", r.status()),
            Err(_) => format!("the speech service at {url} does not answer; trying again"),
        };
        send(Ev::Mic(false));
        if why != told && !send(Ev::Error(why.clone())) {
            return;
        }
        told = why;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Put the conversation with the words heard so far into the model's context (strata's `/v1/feed`): the answer then has
/// only the rest to read. `request` must be what the chat request will be, apart from more words.
pub async fn feed(server: ServerConfig, request: ChatRequest, start: bool) -> Fed {
    let Ok(mut body) = crate::api::client::request_body(&request) else {
        return Fed::Refused("the request".into());
    };
    body["stream"] = Value::Bool(false);
    if start {
        body["start"] = Value::Bool(true);
    }
    let mut req = reqwest::Client::new()
        .post(format!("{}/feed", server.url))
        .json(&body);
    if let Some(key) = &server.api_key {
        req = req.bearer_auth(key);
    }
    req = crate::api::client::with_seamless(req); // the same compacted view as the chat request
    let t = Instant::now();
    let Ok(r) = req.send().await else {
        return Fed::Busy;
    };
    let code = r.status().as_u16();
    let text = r.text().await.unwrap_or_default();
    match code {
        200 => Fed::Ok {
            ms: t.elapsed().as_secs_f64() * 1e3,
        },
        409 if text.contains("another conversation") => Fed::Foreign,
        400 => Fed::Refused(text),
        404 | 405 | 501 => Fed::Missing,
        _ => Fed::Busy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_read_and_unknown_ones_skipped() {
        let t = |s: &str| parse(s).unwrap();
        assert_eq!(
            t(r#"{"ev":"phrase","text":"[S1 uk] Добрий день"}"#),
            Ev::Phrase("[S1 uk] Добрий день".into())
        );
        assert_eq!(
            t(r#"{"ev":"turn","hush":true}"#),
            Ev::Turn {
                hush: true,
                more: false
            }
        );
        assert_eq!(
            t(r#"{"ev":"turn","hush":false,"more":true,"waited":3.1}"#),
            Ev::Turn {
                hush: false,
                more: true
            }
        );
        assert_eq!(t(r#"{"ev":"tick","level":-42.0}"#), Ev::Level(-42.0));
        assert!(parse(r#"{"ev":"something new"}"#).is_none() && parse("nonsense").is_none());
    }

    #[test]
    fn badge_shows_the_microphone() {
        let mut l = Live::default();
        assert!(l.badge().is_none());
        l.on = true;
        assert_eq!(l.badge().unwrap(), ("○ mic not connected".into(), false));
        (l.mic, l.level) = (true, -20.0);
        assert_eq!(l.badge().unwrap(), ("● mic ▇".into(), true));
    }
}
