//! Prompt view (/prompt, Alt+P): show in the chat log what the model
//! actually receives: the system messages and tool definitions at the start
//! of every request, plus the parts of later messages the chat normally
//! hides (recalled memories, skill notes, full tool results). Also the
//! chat-log scrolling (PageUp/PageDown) needed to read it.

use crate::app::{App, ChatEntry};

/// One block of the prompt view: a title line and its text.
pub struct PromptSection {
    pub title: String,
    pub body: String,
}

impl App {
    pub fn toggle_prompt_view(&mut self) {
        self.show_prompt = !self.show_prompt;
        // The prompt is at the top of the log: jump there when opening it.
        self.scroll_top = if self.show_prompt { Some(0) } else { None };
        self.messages.push(ChatEntry::System(if self.show_prompt {
            "Prompt view on: the system messages and tools are at the top of the log \
             (PageUp/PageDown to scroll, End to follow), and hidden parts of messages \
             are shown with ⇢. /prompt or Alt+P to hide."
                .into()
        } else {
            "Prompt view off.".into()
        }));
    }

    /// The start of every request: leading system messages, then tools.
    pub fn prompt_sections(&self) -> Vec<PromptSection> {
        let mut out = Vec::new();
        let head = crate::compact::head_len(&self.conversation);
        for (i, m) in self.conversation[..head].iter().enumerate() {
            let text = m.content.as_deref().unwrap_or("");
            let what = if i == 0 {
                match &self.system_prompt_path {
                    Some(p) => format!("system prompt ({})", p.display()),
                    None => "system prompt (empty: no SYSTEM.md)".into(),
                }
            } else if text.starts_with(crate::skills::SECTION_HEADER) {
                "skills list".into()
            } else {
                "project rules / added instructions".into()
            };
            out.push(PromptSection {
                title: format!(
                    "system message {} · {what} · ≈{} tokens",
                    i + 1,
                    crate::compact::est_text_tokens(text)
                ),
                body: text.to_string(),
            });
        }
        let tools = self.all_tool_definitions();
        let tokens =
            serde_json::to_string(&tools).map_or(0, |j| crate::compact::est_text_tokens(&j));
        let body = tools
            .iter()
            .map(|t| {
                let params = serde_json::to_string(&t.function.parameters).unwrap_or_default();
                format!(
                    "{}: {}\n  parameters: {params}",
                    t.function.name, t.function.description
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        out.push(PromptSection {
            title: format!("tools · {} definitions · ≈{tokens} tokens", tools.len()),
            body,
        });
        out
    }

    /// Scroll the chat log by pages (up = older).
    pub fn scroll_page(&mut self, up: bool) {
        let page = self.chat_view_height.get().saturating_sub(2).max(1);
        let max = self.chat_max_scroll.get();
        let cur = self.scroll_top.unwrap_or(max).min(max);
        self.scroll_top = if up {
            Some(cur.saturating_sub(page))
        } else if cur + page >= max {
            None
        } else {
            Some(cur + page)
        };
    }

    /// Scroll by lines (negative = up, older), e.g. from the mouse wheel.
    pub fn scroll_lines(&mut self, delta: i32) {
        let max = self.chat_max_scroll.get();
        let cur = self.scroll_top.unwrap_or(max).min(max);
        let next = cur.saturating_add_signed(delta as isize);
        self.scroll_top = (next < max).then_some(next);
    }

    pub fn toggle_mouse_scroll(&mut self) {
        use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
        self.mouse_scroll = !self.mouse_scroll;
        let mut out = std::io::stdout();
        let _ = if self.mouse_scroll {
            crossterm::execute!(out, EnableMouseCapture)
        } else {
            crossterm::execute!(out, DisableMouseCapture)
        };
        self.messages.push(ChatEntry::System(
            if self.mouse_scroll {
                "Mouse wheel scrolls the log. To select text, hold Shift while dragging \
                 (Option in iTerm2), or /mouse to turn this off."
            } else {
                "Mouse scrolling off: the terminal selects text normally. Scroll with PgUp/PgDn."
            }
            .into(),
        ));
    }

    pub fn scroll_to(&mut self, top: bool) {
        self.scroll_top = top.then_some(0);
    }
}

#[cfg(test)]
mod tests {
    use crate::app::App;
    use crate::config::mcp_config::McpConfig;
    use crate::config::settings::AppConfig;

    fn app() -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(AppConfig::default(), McpConfig::default(), tx, None).unwrap()
    }

    #[test]
    fn sections_cover_the_head_and_the_tools() {
        let app = app();
        let s = app.prompt_sections();
        let head = crate::compact::head_len(&app.conversation);
        assert_eq!(s.len(), head + 1);
        assert!(s[0].title.starts_with("system message 1 · system prompt"));
        let tools = s.last().unwrap();
        assert!(tools.title.starts_with("tools · "));
        assert!(tools.body.contains("read_file: "), "{}", tools.body);
        assert!(tools.body.contains("parameters: {"));
    }

    #[test]
    fn toggle_and_scroll() {
        let mut app = app();
        assert!(!app.show_prompt);
        app.toggle_prompt_view();
        assert!(app.show_prompt);
        assert_eq!(app.scroll_top, Some(0), "opens at the top");
        app.chat_view_height.set(22);
        app.chat_max_scroll.set(100);
        app.scroll_page(false);
        assert_eq!(app.scroll_top, Some(20));
        for _ in 0..3 {
            app.scroll_page(false);
        }
        assert_eq!(app.scroll_top, Some(80));
        app.scroll_page(false);
        assert_eq!(app.scroll_top, None, "back at the bottom: follow again");
        app.scroll_page(true);
        assert_eq!(app.scroll_top, Some(80));
        app.toggle_prompt_view();
        assert_eq!(app.scroll_top, None);
        app.scroll_lines(-3);
        assert_eq!(app.scroll_top, Some(97), "wheel up from the bottom");
        app.scroll_lines(-200);
        assert_eq!(app.scroll_top, Some(0));
        app.scroll_lines(3);
        assert_eq!(app.scroll_top, Some(3));
        app.scroll_lines(500);
        assert_eq!(app.scroll_top, None, "past the bottom: follow again");
    }
}
