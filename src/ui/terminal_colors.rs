use std::collections::VecDeque;
use std::env;
use std::io;
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyModifiers};

use crate::config::settings::ThemeConfig;
use crate::config::theme::{ColorDepth, Rgb, Theme};

pub fn resolve(config: &ThemeConfig, stdout: &mut io::Stdout) -> (Theme, VecDeque<Event>) {
    let term = env::var("TERM").unwrap_or_default();
    let colorterm = env::var("COLORTERM").unwrap_or_default();
    let term_program = env::var("TERM_PROGRAM").unwrap_or_default();
    let no_color = env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    let depth = match ColorDepth::detect(&term, &colorterm, no_color) {
        ColorDepth::Ansi | ColorDepth::Default
            if term_program == "Apple_Terminal" && !no_color && term != "dumb" =>
        {
            ColorDepth::Indexed
        }
        depth => depth,
    };
    let mut pending = VecDeque::new();
    let background = if cfg!(unix)
        && config.preset != "ansi"
        && matches!(depth, ColorDepth::Indexed | ColorDepth::TrueColor)
    {
        query_background(stdout, &mut pending)
    } else {
        None
    };
    let light_hint = env::var("COLORFGBG")
        .ok()
        .and_then(|value| value.rsplit(';').next()?.parse::<u8>().ok())
        .map(|index| matches!(index, 7 | 10 | 11 | 14 | 15 | 250..=255));
    (
        Theme::for_terminal(
            &config.preset,
            &config.colors,
            depth,
            background,
            light_hint,
        ),
        pending,
    )
}

fn query_background(stdout: &mut io::Stdout, pending: &mut VecDeque<Event>) -> Option<Rgb> {
    if !io::stdin().is_terminal() || !stdout.is_terminal() {
        return None;
    }

    // Query the default background once, before the input thread starts.
    stdout.write_all(b"\x1b]11;?\x1b\\").ok()?;
    stdout.flush().ok()?;

    let deadline = Instant::now() + Duration::from_millis(100);
    let mut reply = BackgroundReply::default();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if !event::poll(remaining).unwrap_or(false) {
            break;
        }
        let Ok(event) = event::read() else { break };
        if let Some(rgb) = reply.push(event, pending) {
            return Some(rgb);
        }
    }
    if !reply.complete_body() {
        pending.extend(reply.events);
    }
    None
}

#[derive(Default)]
struct BackgroundReply {
    events: Vec<Event>,
    body: String,
    saw_esc: bool,
}

impl BackgroundReply {
    fn push(&mut self, event: Event, pending: &mut VecDeque<Event>) -> Option<Rgb> {
        // On Unix crossterm decodes OSC as ordinary keys, with ESC-prefixed
        // characters reported as Alt keys. Keep unrelated input in order.
        let (code, modifiers) = match event {
            Event::Key(key) => (key.code, key.modifiers),
            _ => {
                pending.push_back(event);
                return None;
            }
        };
        let starts_reply = (code, modifiers) == (KeyCode::Char(']'), KeyModifiers::ALT);
        if !self.events.is_empty() {
            if let Some(rgb) = parse_background(&self.body) {
                if (code, modifiers) == (KeyCode::Char('g'), KeyModifiers::CONTROL)
                    || (code, modifiers) == (KeyCode::Char('\\'), KeyModifiers::ALT)
                    || (self.saw_esc
                        && (code, modifiers) == (KeyCode::Char('\\'), KeyModifiers::NONE))
                {
                    return Some(rgb);
                }
                if !self.saw_esc && (code, modifiers) == (KeyCode::Esc, KeyModifiers::NONE) {
                    self.events.push(event);
                    self.saw_esc = true;
                    return None;
                }
            }
            if !self.saw_esc
                && let KeyCode::Char(ch) = code
                && (modifiers - KeyModifiers::SHIFT).is_empty()
                && self.body.len() < 24
            {
                self.body.push(ch);
                if "11;rgb:".starts_with(&self.body)
                    || self.body.strip_prefix("11;rgb:").is_some_and(|rgb| {
                        rgb.bytes()
                            .all(|byte| byte.is_ascii_hexdigit() || byte == b'/')
                    })
                {
                    self.events.push(event);
                    return None;
                }
            }
            pending.extend(self.events.drain(..));
            self.body.clear();
            self.saw_esc = false;
        }
        if starts_reply {
            self.events.push(event);
        } else {
            pending.push_back(event);
        }
        None
    }

    fn complete_body(&self) -> bool {
        parse_background(&self.body).is_some()
    }
}

fn parse_background(reply: &str) -> Option<Rgb> {
    let mut channels = reply.strip_prefix("11;rgb:")?.split('/');
    let mut channel = || {
        let hex = channels.next()?;
        if !(1..=4).contains(&hex.len()) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let value = u32::from_str_radix(hex, 16).ok()?;
        let max = (1 << (4 * hex.len())) - 1;
        Some(((value * 255 + max / 2) / max) as u8)
    };
    let rgb = (channel()?, channel()?, channel()?);
    channels.next().is_none().then_some(rgb)
}
