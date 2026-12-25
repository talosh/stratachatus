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

/// The levels a model thinks at, as its server reports them (`/v1/models`
/// `reasoning_efforts` and `thinking_off`) or `[thinking] levels` says.
/// `Default` is always there: it sends nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Levels(Vec<Level>);

impl Levels {
    /// From effort words (unknown words are left out). `off`: whether thinking
    /// can be turned off; None = only if an off word is listed. None when no
    /// word is known, so a list chatus cannot read limits nothing.
    pub fn from_words<S: AsRef<str>>(words: &[S], off: Option<bool>) -> Option<Levels> {
        let mut found: Vec<Level> = words
            .iter()
            .filter_map(|w| Level::parse(w.as_ref()))
            .filter(|&l| l != Level::Default)
            .collect();
        match off {
            Some(true) if !found.contains(&Level::Off) => found.push(Level::Off),
            Some(false) => found.retain(|&l| l != Level::Off),
            _ => {}
        }
        if found.iter().all(|&l| l == Level::Off) {
            return None;
        }
        Some(Levels(
            CYCLE
                .iter()
                .copied()
                .filter(|l| found.contains(l))
                .collect(),
        ))
    }

    pub fn has(&self, level: Level) -> bool {
        level == Level::Default || self.0.contains(&level)
    }

    /// The nearest level the model has: the next one up, else the next one
    /// down (off becomes the lowest, max the highest, a missing medium high).
    pub fn clamp(&self, level: Level) -> Level {
        if self.has(level) {
            return level;
        }
        let i = CYCLE.iter().position(|&l| l == level).unwrap_or(0);
        CYCLE[i..]
            .iter()
            .chain(CYCLE[..i].iter().rev())
            .copied()
            .find(|&l| l != Level::Default && self.has(l))
            .unwrap_or(Level::Default)
    }

    /// "low, medium, high".
    pub fn names(&self) -> String {
        self.0
            .iter()
            .map(|l| l.name())
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn cycle(&self) -> Vec<Level> {
        CYCLE.iter().copied().filter(|&l| self.has(l)).collect()
    }
}

static AVAILABLE: std::sync::RwLock<Option<Levels>> = std::sync::RwLock::new(None);

/// What the current server's model offers; None = not reported (all levels).
pub fn set_available(levels: Option<Levels>) {
    *AVAILABLE.write().unwrap_or_else(|e| e.into_inner()) = levels;
}

pub fn available() -> Option<Levels> {
    AVAILABLE.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `level` as the model can take it.
pub fn clamp_in(levels: Option<&Levels>, level: Level) -> Level {
    levels.map_or(level, |l| l.clamp(level))
}

/// The next level in Alt+T order among those the model has.
pub fn next_in(levels: Option<&Levels>, level: Level) -> Level {
    let Some(levels) = levels else {
        return level.next();
    };
    let cycle = levels.cycle();
    let level = levels.clamp(level);
    let i = cycle.iter().position(|&l| l == level).unwrap_or(0);
    cycle[(i + 1) % cycle.len()]
}

/// One step up or down among the levels the model has, stopping at the ends.
pub fn step_in(levels: Option<&Levels>, level: Level, up: bool) -> Level {
    let Some(levels) = levels else {
        return level.step(up);
    };
    let cycle = levels.cycle();
    let level = levels.clamp(level);
    let i = cycle.iter().position(|&l| l == level).unwrap_or(0);
    let j = if up {
        (i + 1).min(cycle.len() - 1)
    } else {
        i.saturating_sub(1)
    };
    cycle[j]
}

/// `reasoning_effort` for side jobs that want no thinking (memory notes,
/// filing): "none", or the lowest level of a model that always thinks.
pub fn quiet_word_in(levels: Option<&Levels>) -> Option<String> {
    clamp_in(levels, Level::Off).wire().map(str::to_string)
}

pub fn quiet_word() -> Option<String> {
    quiet_word_in(available().as_ref())
}

/// Whether the model can think not at all.
pub fn can_turn_off_in(levels: Option<&Levels>) -> bool {
    levels.is_none_or(|l| l.has(Level::Off))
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
    fn a_model_without_off_or_max_gets_its_nearest_levels() {
        let three = Levels::from_words(&["low", "medium", "high"], Some(false)).unwrap();
        let l = Some(&three);
        assert_eq!(three.names(), "low, medium, high");
        assert_eq!(clamp_in(l, Level::Off), Level::Low);
        assert_eq!(clamp_in(l, Level::Max), Level::High);
        assert_eq!(clamp_in(l, Level::Medium), Level::Medium);
        assert_eq!(clamp_in(l, Level::Default), Level::Default);
        assert_eq!(quiet_word_in(l).as_deref(), Some("low"));
        assert_eq!(quiet_word_in(None).as_deref(), Some("none"));
        assert!(!can_turn_off_in(l));
        assert!(can_turn_off_in(None));
        // Alt+T and Shift+arrows skip what is not there
        assert_eq!(next_in(l, Level::Default), Level::Low);
        assert_eq!(next_in(l, Level::High), Level::Default);
        assert_eq!(next_in(l, Level::Max), Level::Default);
        assert_eq!(step_in(l, Level::Default, true), Level::Low);
        assert_eq!(step_in(l, Level::High, true), Level::High);
        assert_eq!(step_in(l, Level::Low, false), Level::Default);
        assert_eq!(next_in(None, Level::Default), Level::Off);
    }

    #[test]
    fn level_lists_as_servers_write_them() {
        // Qwen4 on strata: no medium, which goes up to high
        let qwen = Levels::from_words(&["off", "low", "high", "xhigh"], None).unwrap();
        assert_eq!(qwen.clamp(Level::Medium), Level::High);
        assert!(qwen.has(Level::Off));
        // thinking_off true adds off; unknown words are left out
        let on = Levels::from_words(&["low", "turbo", "high"], Some(true)).unwrap();
        assert_eq!(on.names(), "off, low, high");
        // nothing readable limits nothing
        assert_eq!(Levels::from_words(&["turbo"], None), None);
        assert_eq!(Levels::from_words::<&str>(&[], Some(false)), None);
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
