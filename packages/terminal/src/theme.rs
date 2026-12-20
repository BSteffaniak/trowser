//! Styles for rendered web documents.
//!
//! Built on BMUX's terminal-default component theme, so documents use the
//! terminal's own palette (and its light/dark choice) instead of fixed RGB.

use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui_components::theme::ComponentTheme;
use trowser_render::TextStyle;

/// Styles for every document element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentTheme {
    /// Shared component palette.
    pub components: ComponentTheme,
    /// Body text.
    pub text: Style,
    /// Level 1 heading.
    pub heading1: Style,
    /// Level 2 heading.
    pub heading2: Style,
    /// Level 3 and deeper headings.
    pub heading3: Style,
    /// Rule under level 1 and 2 headings.
    pub heading_rule: Style,
    /// Link text.
    pub link: Style,
    /// The focused link or control.
    pub focused: Style,
    /// Inline code.
    pub code: Style,
    /// Code block text.
    pub code_block: Style,
    /// Code block language label.
    pub code_label: Style,
    /// Quote bar.
    pub quote_bar: Style,
    /// Quote text.
    pub quote_text: Style,
    /// List markers.
    pub marker: Style,
    /// Secondary text: captions, image labels, metadata.
    pub muted: Style,
    /// Table borders and rules.
    pub border: Style,
    /// Table header cells.
    pub table_header: Style,
    /// Form controls.
    pub control: Style,
    /// Highlighted text (`<mark>`).
    pub mark: Style,
    /// Search matches.
    pub search_match: Style,
    /// The current search match.
    pub search_current: Style,
    /// Hint labels shown in link-hint mode.
    pub hint_label: Style,
    /// Collapsed page-chrome summaries.
    pub region: Style,
}

impl DocumentTheme {
    /// The default theme, following the terminal palette.
    #[must_use]
    pub const fn terminal() -> Self {
        let components = ComponentTheme::terminal_default();
        Self {
            components,
            text: Style::new(),
            heading1: Style::new()
                .fg(Color::BrightWhite)
                .add_modifier(Modifier::BOLD),
            heading2: Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            heading3: Style::new().add_modifier(Modifier::BOLD),
            heading_rule: Style::new().fg(Color::BrightBlack),
            link: Style::new()
                .fg(Color::Blue)
                .add_modifier(Modifier::UNDERLINE),
            focused: Style::new()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::UNDERLINE),
            code: Style::new().fg(Color::Yellow),
            code_block: Style::new().fg(Color::Yellow),
            code_label: Style::new().fg(Color::BrightBlack),
            quote_bar: Style::new().fg(Color::Green),
            quote_text: Style::new().add_modifier(Modifier::ITALIC),
            marker: Style::new().fg(Color::Cyan),
            muted: Style::new().fg(Color::BrightBlack),
            border: Style::new().fg(Color::BrightBlack),
            table_header: Style::new().add_modifier(Modifier::BOLD),
            control: Style::new().fg(Color::Magenta),
            mark: Style::new().fg(Color::Black).bg(Color::Yellow),
            search_match: Style::new()
                .fg(Color::Black)
                .bg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
            search_current: Style::new()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            hint_label: Style::new()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            region: Style::new().fg(Color::BrightBlack),
        }
    }

    /// Style of a heading level.
    #[must_use]
    pub const fn heading(&self, level: u8) -> Style {
        match level {
            0 | 1 => self.heading1,
            2 => self.heading2,
            _ => self.heading3,
        }
    }

    /// Style of an inline run.
    #[must_use]
    pub const fn inline(&self, style: TextStyle, link: bool) -> Style {
        let mut out = if link { self.link } else { self.text };
        if style.contains(TextStyle::CODE) {
            out = out.patch(self.code);
        }
        if style.contains(TextStyle::MARK) {
            out = out.patch(self.mark);
        }
        if style.contains(TextStyle::STRONG) {
            out = out.add_modifier(Modifier::BOLD);
        }
        if style.contains(TextStyle::EMPHASIS) {
            out = out.add_modifier(Modifier::ITALIC);
        }
        if style.contains(TextStyle::MUTED) && !link {
            out = out.patch(self.muted);
        }
        if style.contains(TextStyle::STRIKE) {
            out = out.add_modifier(Modifier::CROSSED_OUT);
        }
        out
    }
}

impl Default for DocumentTheme {
    fn default() -> Self {
        Self::terminal()
    }
}
