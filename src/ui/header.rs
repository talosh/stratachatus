use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::api::context::short;
use crate::api::types::Speed;
use crate::app::{App, Tint};
use crate::app_context::CompressionStatus;
use crate::config::theme::Theme;

/// Rows the header takes, borders included.
pub const HEIGHT: u16 = 6;

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    let version = env!("CARGO_PKG_VERSION");

    // Health indicator
    let (health_label, health_color) = match app.server_healthy {
        Some(true) => (" Online", theme.tool_ok),
        Some(false) => (" Offline", theme.tool_denied),
        None => (" Checking", theme.thinking_header),
    };

    // Memory indicator
    let mem_label = if app.memory.is_some() {
        " [mem]"
    } else if app.memory_disabled_reason.is_some() {
        " [mem:off]"
    } else {
        ""
    };

    // Background tasks indicator
    let bg_count = app.bg_tasks.active_count();

    // Line 1: model, server, health, memory
    let mut line1_spans = vec![
        Span::styled("Model: ", Style::default().fg(theme.muted)),
        Span::styled(&app.active_model, Style::default().fg(theme.fg)),
        Span::styled("  Server: ", Style::default().fg(theme.muted)),
        Span::styled(&app.active_server_name, Style::default().fg(theme.fg)),
        Span::styled("  Status: ", Style::default().fg(theme.muted)),
        Span::styled("●", Style::default().fg(health_color)),
        Span::styled(health_label, Style::default().fg(theme.fg)),
    ];

    if !mem_label.is_empty() {
        line1_spans.push(Span::styled(mem_label, Style::default().fg(theme.muted)));
    }

    if bg_count > 0 {
        // Up to three by name and age; past that, the count.
        let label = if bg_count <= 3 {
            app.bg_tasks.running_brief()
        } else {
            format!("{bg_count} bg")
        };
        line1_spans.push(Span::styled(
            format!("  \u{2699} {label}"),
            Style::default().fg(theme.accent),
        ));
    }

    // Thinking level (Claude Code style indicator); hidden at the default.
    let level = app.effective_thinking();
    if level != crate::thinking::Level::Default || app.thinking_budget.is_some() {
        let mut label = format!("  \u{2234} think {}", level.name());
        if app.turn_ultrathink {
            label.push_str(" (ultrathink)");
        }
        if let Some(b) = app.thinking_budget {
            label.push_str(&format!(
                " \u{2264}{}",
                crate::api::context::short(b.into())
            ));
        }
        line1_spans.push(Span::styled(
            label,
            Style::default().fg(theme.thinking_header),
        ));
    }

    // Continuous operation: cycle and what it is doing.
    if let Some((text, tint)) = app.auto_header() {
        line1_spans.push(Span::styled(
            format!("  {text}"),
            Style::default().fg(super::tint(theme, tint)),
        ));
    }

    let line1 = Line::from(line1_spans);

    // Line 2: context window usage, last turn and its speed
    let width = area.width.saturating_sub(2) as usize;
    let line2 = context_line(app, theme, width);
    // Line 3: the request in progress, stage by stage; else the last one
    let line_live = fit(
        live_parts(app)
            .into_iter()
            .map(|g| {
                g.into_iter()
                    .map(|(t, tint)| Span::styled(t, Style::default().fg(super::tint(theme, tint))))
                    .collect()
            })
            .collect(),
        width,
    );
    // Line 4: when compression starts, what it is doing, what it saved
    let line3 = fit(
        compression_parts(&app.compression_status())
            .into_iter()
            .map(|g| {
                g.into_iter()
                    .map(|(t, tint)| Span::styled(t, Style::default().fg(super::tint(theme, tint))))
                    .collect()
            })
            .collect(),
        width,
    );

    let block = Block::default()
        .title(Line::from(vec![
            Span::styled(
                "chatus",
                Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" v{version}"), Style::default().fg(theme.muted)),
        ]))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border));

    let header = Paragraph::new(vec![line1, line2, line_live, line3]).block(block);

    f.render_widget(header, area);
}

/// "Context: 12.3k / 262k (4.7%) · last 11.9k in (11.2k cached) / 412 out ·
/// prefill 312 @ 590 t/s · gen 41.3 t/s", as much as fits in `width`.
/// The percentage turns accent at 70% and red at 90%.
fn context_line<'a>(app: &App, theme: &Theme, width: usize) -> Line<'a> {
    let muted = Style::default().fg(theme.muted);
    let mut groups: Vec<Vec<Span<'a>>> = Vec::new();
    match app.context_used {
        None => {
            let label = match app.context_limit {
                Some((n, _)) => format!("Context: — / {}", short(n)),
                None => "Context: \u{2014}".to_string(),
            };
            groups.push(vec![Span::styled(
                label,
                muted.add_modifier(Modifier::ITALIC),
            )]);
        }
        Some((used, est)) => {
            let approx = if est { "≈" } else { "" };
            let mut spans = vec![
                Span::styled("Context: ", muted),
                Span::styled(
                    format!("{approx}{}", short(used)),
                    Style::default().fg(theme.fg),
                ),
            ];
            if let Some((limit, _)) = app.context_limit {
                let pct = used as f64 * 100.0 / limit as f64;
                let color = if pct >= 90.0 {
                    theme.tool_denied
                } else if pct >= 70.0 {
                    theme.accent
                } else {
                    theme.fg
                };
                spans.push(Span::styled(format!(" / {} ", short(limit)), muted));
                spans.push(Span::styled(
                    format!("({pct:.1}%)"),
                    Style::default().fg(color),
                ));
            }
            groups.push(spans);
            if let Some(ref u) = app.last_token_usage {
                let cached = u
                    .cached_tokens()
                    .filter(|&c| c > 0)
                    .map(|c| format!(" ({} cached)", short(c.into())))
                    .unwrap_or_default();
                groups.push(vec![Span::styled(
                    format!(
                        " · last {}{} in{cached} / {} out",
                        approx,
                        short(u.prompt_tokens.into()),
                        short(u.completion_tokens.into())
                    ),
                    muted,
                )]);
            }
        }
    }
    for part in app.last_speed.as_ref().map(speed_parts).unwrap_or_default() {
        groups.push(vec![Span::styled(format!(" · {part}"), muted)]);
    }
    fit(groups, width)
}

/// The turn's request in progress, else the warm-up, else where the last
/// one's time went.
fn live_parts(app: &App) -> Vec<Vec<(String, Tint)>> {
    if let Some(l) = app.live.as_ref().or(app.warm_live.as_ref()) {
        return l.line(app.anim_frame);
    }
    match &app.last_live {
        Some(s) => s.line(),
        None => vec![vec![("No request yet".to_string(), Tint::Muted)]],
    }
}

/// The first group, then each next one while the line still fits.
fn fit<'a>(groups: Vec<Vec<Span<'a>>>, width: usize) -> Line<'a> {
    let mut spans = Vec::new();
    let mut used = 0;
    for (i, group) in groups.into_iter().enumerate() {
        let w: usize = group.iter().map(Span::width).sum();
        if i > 0 && used + w > width {
            break;
        }
        used += w;
        spans.extend(group);
    }
    Line::from(spans)
}

fn rate(r: f64) -> String {
    if r >= 100.0 {
        format!("{r:.0}")
    } else {
        format!("{r:.1}")
    }
}

/// "prefill 312 @ 590 t/s", "gen 41.3 t/s"; "≈" when chatus timed it.
fn speed_parts(s: &Speed) -> Vec<String> {
    let approx = if s.measured { "≈" } else { "" };
    let mut parts = Vec::new();
    if let Some(r) = s.prefill_rate {
        parts.push(format!(
            "prefill {} @ {approx}{} t/s",
            short(s.prefill_tokens),
            rate(r)
        ));
    }
    if let Some(r) = s.gen_rate {
        parts.push(format!("gen {approx}{} t/s", rate(r)));
    }
    parts
}

/// "Compression: idle from 33.6k, full at 76.8k · compressing segment 7 ·
/// 3 staged −6.2k · recovered 18.4k · last segment 2.9k→210 in 14s", in
/// groups that are dropped from the end when the line is narrow.
fn compression_parts(c: &CompressionStatus) -> Vec<Vec<(String, Tint)>> {
    let mut thresholds = Vec::new();
    if c.auto {
        if let Some(n) = c.idle_at {
            thresholds.push(format!("idle from {}", short(n)));
        }
        if let Some(n) = c.full_at {
            thresholds.push(format!("full at {}", short(n)));
        }
    }
    let first = match (c.auto, thresholds.is_empty()) {
        (false, _) => "auto off".to_string(),
        (true, true) => "\u{2014}".to_string(),
        (true, false) => thresholds.join(", "),
    };
    let mut groups = vec![vec![
        ("Compression: ".to_string(), Tint::Muted),
        (first, Tint::Fg),
    ]];
    let sep = || (" · ".to_string(), Tint::Muted);
    if let Some(a) = &c.activity {
        groups.push(vec![sep(), (a.clone(), Tint::Accent)]);
    } else if c.waits_for_reply {
        groups.push(vec![sep(), ("waits for a reply".into(), Tint::Muted)]);
    }
    if c.staged > 0 {
        groups.push(vec![
            sep(),
            (
                format!("{} staged −{}", c.staged, short(c.staged_savings)),
                Tint::Fg,
            ),
        ]);
    }
    if c.recovered > 0 {
        groups.push(vec![
            sep(),
            (format!("recovered {}", short(c.recovered)), Tint::Ok),
        ]);
    }
    if let Some(l) = c.last {
        groups.push(vec![
            sep(),
            (
                format!(
                    "last {} {}→{} in {}s",
                    if l.segment { "segment" } else { "full" },
                    short(l.before),
                    short(l.after),
                    l.secs
                ),
                Tint::Muted,
            ),
        ]);
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(groups: &[Vec<(String, Tint)>]) -> Vec<String> {
        groups
            .iter()
            .map(|g| g.iter().map(|(t, _)| t.as_str()).collect())
            .collect()
    }

    fn render(app: &App, width: u16) -> String {
        use ratatui::{Terminal, backend::TestBackend};
        let theme = Theme::from_config("dark", &Default::default());
        let mut t = Terminal::new(TestBackend::new(width, HEIGHT)).unwrap();
        t.draw(|f| draw(f, app, &theme, f.area())).unwrap();
        let b = t.backend().buffer().clone();
        (0..b.area.height)
            .map(|y| {
                let row: String = (0..b.area.width).map(|x| b[(x, y)].symbol()).collect();
                row.trim_end().to_string() + "\n"
            })
            .collect()
    }

    #[test]
    fn the_live_line_follows_the_request_then_says_where_its_time_went() {
        use crate::api::types::PromptProgress;
        use crate::live::{Live, Outcome, Signal};
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Default::default(), Default::default(), tx, None).unwrap();
        assert!(render(&app, 140).contains("No request yet"));
        let mut live = Live::new(false, std::time::Duration::from_millis(40));
        live.feed(Signal::Sent {
            sent: 75 << 20,
            total: 75 << 20,
        });
        live.feed(Signal::Accepted);
        for (processed, ms) in [(20_000, 0), (30_000, 8_000), (40_000, 16_000)] {
            live.feed(Signal::Progress(PromptProgress {
                total: 76_000,
                cache: 13_000,
                processed,
                time_ms: ms,
            }));
        }
        app.live = Some(live);
        let screen = render(&app, 140);
        println!("{screen}");
        assert!(
            screen.contains("Reading prompt ") && screen.contains("▕██████"),
            "{screen}"
        );
        assert!(screen.contains("40.0k / 76.0k"), "{screen}");
        assert!(screen.contains("1.25k t/s"), "{screen}");
        // narrow: the stage and the bar stay, the rest goes
        let narrow = render(&app, 60);
        println!("{narrow}");
        assert!(narrow.contains("Reading prompt"), "{narrow}");
        app.last_live = Some(app.live.take().unwrap().finish(Outcome::Done, None));
        let screen = render(&app, 140);
        println!("{screen}");
        assert!(screen.contains("Last request"), "{screen}");
        assert!(screen.contains("read "), "{screen}");
    }

    #[test]
    fn speed_shows_server_rates_and_marks_client_timing() {
        let s = Speed {
            prefill_tokens: 312,
            prefill_rate: Some(590.4),
            gen_tokens: 412,
            gen_rate: Some(41.27),
            measured: false,
        };
        assert_eq!(speed_parts(&s), ["prefill 312 @ 590 t/s", "gen 41.3 t/s"]);
        let s = Speed {
            prefill_rate: None,
            measured: true,
            ..s
        };
        assert_eq!(speed_parts(&s), ["gen ≈41.3 t/s"]);
    }

    #[test]
    fn compression_line_tells_when_and_what() {
        let mut c = CompressionStatus {
            auto: true,
            idle_at: Some(33_600),
            full_at: Some(76_800),
            ..Default::default()
        };
        assert_eq!(
            text(&compression_parts(&c)),
            ["Compression: idle from 33.6k, full at 76.8k"]
        );
        c.activity = Some("compressing segment 7".into());
        c.staged = 3;
        c.staged_savings = 6_200;
        c.recovered = 18_400;
        c.last = Some(crate::app_context::LastCompression {
            segment: true,
            before: 2_900,
            after: 210,
            secs: 14,
        });
        assert_eq!(
            text(&compression_parts(&c))[1..],
            [
                " · compressing segment 7",
                " · 3 staged −6.2k",
                " · recovered 18.4k",
                " · last segment 2.9k→210 in 14s"
            ]
        );
        c.activity = None;
        c.waits_for_reply = true;
        assert_eq!(text(&compression_parts(&c))[1], " · waits for a reply");
        c.auto = false;
        assert_eq!(text(&compression_parts(&c))[0], "Compression: auto off");
    }

    #[test]
    fn narrow_lines_drop_whole_groups_from_the_end() {
        let g = |t: &str| vec![Span::raw(t.to_string())];
        let line = fit(vec![g("Context: 1k"), g(" · last"), g(" · gen 4 t/s")], 20);
        let shown: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(shown, "Context: 1k · last");
        // The first group stays even when it is too wide.
        assert_eq!(fit(vec![g("Context: 1k")], 3).spans.len(), 1);
    }
}
