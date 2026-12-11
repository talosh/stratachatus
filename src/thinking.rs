//! Thinking (reasoning effort) levels, Claude Code style: `/think` to show or
//! set the level, Shift+→/← to raise or lower it, Alt+T to cycle it, `ultrathink` in a message for one
//! max-effort turn. Sent as OpenAI `reasoning_effort` (strata, vLLM, OpenAI);
//! the optional budget as `reasoning_budget_tokens` (strata, llama.cpp).

/// Levels in cycling order. `Default` sends nothing (server/model default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Level {
    Default,
    Off,
    Low,
    Medium,
    High,
    Max,
}

pub const CYCLE: [Level; 6] = [
    Level::Default,
    Level::Off,
    Level::Low,
    Level::Medium,
    Level::High,
    Level::Max,
];

impl Level {
    pub fn parse(s: &str) -> Option<Level> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "default" | "auto" | "server" => Level::Default,
            "off" | "none" | "0" | "no" => Level::Off,
            "low" | "minimal" | "min" => Level::Low,
            "medium" | "med" | "mid" => Level::Medium,
            "high" | "on" => Level::High,
            "max" | "xhigh" | "ultra" | "ultrathink" => Level::Max,
            _ => return None,
        })
    }

    /// Value for `reasoning_effort`; None = do not send the field.
    pub fn wire(self) -> Option<&'static str> {
        match self {
            Level::Default => None,
            Level::Off => Some("none"),
            Level::Low => Some("low"),
            Level::Medium => Some("medium"),
            Level::High => Some("high"),
            Level::Max => Some("xhigh"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Level::Default => "default",
            Level::Off => "off",
            Level::Low => "low",
            Level::Medium => "medium",
            Level::High => "high",
            Level::Max => "max",
        }
    }

    pub fn next(self) -> Level {
        let i = CYCLE.iter().position(|&l| l == self).unwrap_or(0);
        CYCLE[(i + 1) % CYCLE.len()]
    }

    /// One level up or down in the same order, stopping at the ends.
    pub fn step(self, up: bool) -> Level {
        let i = CYCLE.iter().position(|&l| l == self).unwrap_or(0);
        let j = if up {
            (i + 1).min(CYCLE.len() - 1)
        } else {
            i.saturating_sub(1)
        };
        CYCLE[j]
    }
}

/// `ultrathink` as a word anywhere in the message (Claude Code convention).
pub fn wants_ultrathink(text: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric())
        .any(|w| w.eq_ignore_ascii_case("ultrathink"))
}

/// Parsed `/think` arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Show,
    Set(Level),
    Budget(Option<u32>),
    Invalid(String),
}

pub fn parse_command(arg: Option<&str>) -> Command {
    let Some(arg) = arg.map(str::trim).filter(|a| !a.is_empty()) else {
        return Command::Show;
    };
    let mut parts = arg.split_whitespace();
    let first = parts.next().unwrap_or("");
    if first.eq_ignore_ascii_case("budget") {
        return match parts.next() {
            None => Command::Invalid("usage: /think budget <tokens|off>".into()),
            Some(v) if Level::parse(v) == Some(Level::Off) || v == "default" => {
                Command::Budget(None)
            }
            Some(v) => match v.replace(['_', ','], "").parse::<u32>() {
                Ok(n) => Command::Budget(Some(n)),
                Err(_) => Command::Invalid(format!("not a token count: {v}")),
            },
        };
    }
    match Level::parse(first) {
        Some(l) => Command::Set(l),
        None => Command::Invalid(format!(
            "unknown level '{first}'. Levels: default, off, low, medium, high, max"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_stops_at_both_ends() {
        assert_eq!(Level::Default.step(false), Level::Default);
        assert_eq!(Level::Default.step(true), Level::Off);
        assert_eq!(Level::High.step(true), Level::Max);
        assert_eq!(Level::Max.step(true), Level::Max);
        assert_eq!(Level::Max.step(false), Level::High);
    }

    #[test]
    fn levels_round_trip_and_cycle() {
        for l in CYCLE {
            assert_eq!(Level::parse(l.name()), Some(l));
        }
        assert_eq!(Level::High.next(), Level::Max);
        assert_eq!(Level::Max.next(), Level::Default);
        assert_eq!(Level::parse("XHIGH"), Some(Level::Max));
        assert_eq!(Level::parse("none"), Some(Level::Off));
        assert_eq!(Level::Default.wire(), None);
        assert_eq!(Level::Off.wire(), Some("none"));
        assert_eq!(Level::Max.wire(), Some("xhigh"));
    }

    #[test]
    fn ultrathink_keyword() {
        assert!(wants_ultrathink("ultrathink: why does this deadlock?"));
        assert!(wants_ultrathink("please UltraThink about it"));
        assert!(!wants_ultrathink("ultrathinking is not the keyword"));
        assert!(!wants_ultrathink("think hard"));
    }

    #[test]
    fn commands() {
        assert_eq!(parse_command(None), Command::Show);
        assert_eq!(parse_command(Some("  ")), Command::Show);
        assert_eq!(parse_command(Some("high")), Command::Set(Level::High));
        assert_eq!(
            parse_command(Some("budget 4096")),
            Command::Budget(Some(4096))
        );
        assert_eq!(
            parse_command(Some("budget 8_192")),
            Command::Budget(Some(8192))
        );
        assert_eq!(parse_command(Some("budget off")), Command::Budget(None));
        assert!(matches!(parse_command(Some("budget")), Command::Invalid(_)));
        assert!(matches!(
            parse_command(Some("budget lots")),
            Command::Invalid(_)
        ));
        assert!(matches!(parse_command(Some("turbo")), Command::Invalid(_)));
    }
}
