//! Styles for rendered web documents.
//!
//! Built on BMUX's terminal-default component theme, so documents use the
//! terminal's own palette (and its light/dark choice) instead of fixed RGB.

use bmux_tui::capabilities::{TerminalBackground, TerminalColorDepth};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui_components::button::ButtonStyles;
use bmux_tui_components::modal_frame::ModalTheme;
use bmux_tui_components::progress_bar::ProgressBarStyles;
use bmux_tui_components::selectable_list::SelectableListStyles;
use bmux_tui_components::tab_bar::TabBarStyles;
use bmux_tui_components::theme::ComponentTheme;
use bmux_tui_components::toast_stack::ToastStackStyles;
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

/// Light or dark chrome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ThemeVariant {
    /// Light surfaces with dark text.
    Light,
    /// Dark surfaces with light text.
    #[default]
    Dark,
}

impl ThemeVariant {
    /// The variant for the terminal's background when it is known, else dark.
    #[must_use]
    pub const fn for_background(background: TerminalBackground) -> Self {
        match background {
            TerminalBackground::Light => Self::Light,
            TerminalBackground::Dark | TerminalBackground::Unknown => Self::Dark,
        }
    }
}

/// The colors of the browser chrome, from the darkest layer up.
///
/// The tab strip is the base; the toolbar and the active tab share one
/// raised surface so the tab reads as part of the toolbar; the omnibox is an
/// inset well in the toolbar; popups float above everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromePalette {
    /// Tab strip background.
    pub strip: Color,
    /// Toolbar and active tab background.
    pub toolbar: Color,
    /// An inactive tab under the pointer.
    pub tab_hover: Color,
    /// Omnibox well.
    pub omnibox: Color,
    /// Omnibox well while editing.
    pub omnibox_focus: Color,
    /// Popups, the find bar, bubbles and toasts.
    pub raised: Color,
    /// A button under the pointer.
    pub hover: Color,
    /// A button being pressed.
    pub pressed: Color,
    /// Primary text.
    pub text: Color,
    /// Secondary text: paths, inactive tabs, separators.
    pub muted: Color,
    /// Disabled controls.
    pub faint: Color,
    /// Interactive accent: focus, progress, the selected mode.
    pub accent: Color,
    /// Text on the accent color.
    pub on_accent: Color,
    /// Secure connections and success.
    pub secure: Color,
    /// Insecure connections and warnings.
    pub warning: Color,
    /// Errors.
    pub danger: Color,
    /// Borders of floating panels.
    pub border: Color,
    /// Selected rows of popups.
    pub selection: Color,
}

impl ChromePalette {
    /// The truecolor dark palette.
    pub const DARK: Self = Self {
        strip: Color::Rgb(19, 20, 23),
        toolbar: Color::Rgb(52, 54, 62),
        tab_hover: Color::Rgb(36, 38, 44),
        omnibox: Color::Rgb(29, 30, 35),
        omnibox_focus: Color::Rgb(22, 23, 27),
        raised: Color::Rgb(58, 61, 70),
        hover: Color::Rgb(74, 77, 88),
        pressed: Color::Rgb(90, 94, 107),
        text: Color::Rgb(232, 234, 237),
        muted: Color::Rgb(154, 160, 170),
        faint: Color::Rgb(92, 97, 107),
        accent: Color::Rgb(138, 180, 248),
        on_accent: Color::Rgb(16, 24, 40),
        secure: Color::Rgb(129, 201, 149),
        warning: Color::Rgb(253, 214, 99),
        danger: Color::Rgb(242, 139, 130),
        border: Color::Rgb(92, 96, 110),
        selection: Color::Rgb(52, 76, 120),
    };

    /// The truecolor light palette.
    pub const LIGHT: Self = Self {
        strip: Color::Rgb(222, 225, 230),
        toolbar: Color::Rgb(255, 255, 255),
        tab_hover: Color::Rgb(236, 238, 241),
        omnibox: Color::Rgb(239, 241, 244),
        omnibox_focus: Color::Rgb(255, 255, 255),
        raised: Color::Rgb(255, 255, 255),
        hover: Color::Rgb(232, 234, 237),
        pressed: Color::Rgb(218, 220, 224),
        text: Color::Rgb(32, 33, 36),
        muted: Color::Rgb(95, 99, 104),
        faint: Color::Rgb(176, 180, 186),
        accent: Color::Rgb(26, 115, 232),
        on_accent: Color::Rgb(255, 255, 255),
        secure: Color::Rgb(24, 128, 56),
        warning: Color::Rgb(176, 96, 0),
        danger: Color::Rgb(217, 48, 37),
        border: Color::Rgb(200, 204, 210),
        selection: Color::Rgb(210, 227, 252),
    };

    /// The dark palette in the 16 ANSI colors.
    pub const DARK_ANSI: Self = Self {
        strip: Color::Black,
        toolbar: Color::BrightBlack,
        tab_hover: Color::Black,
        omnibox: Color::Black,
        omnibox_focus: Color::Black,
        raised: Color::BrightBlack,
        hover: Color::Blue,
        pressed: Color::Cyan,
        text: Color::BrightWhite,
        muted: Color::White,
        faint: Color::BrightBlack,
        accent: Color::BrightCyan,
        on_accent: Color::Black,
        secure: Color::BrightGreen,
        warning: Color::BrightYellow,
        danger: Color::BrightRed,
        border: Color::White,
        selection: Color::Blue,
    };

    /// The light palette in the 16 ANSI colors.
    pub const LIGHT_ANSI: Self = Self {
        strip: Color::White,
        toolbar: Color::BrightWhite,
        tab_hover: Color::White,
        omnibox: Color::White,
        omnibox_focus: Color::BrightWhite,
        raised: Color::BrightWhite,
        hover: Color::White,
        pressed: Color::Cyan,
        text: Color::Black,
        muted: Color::BrightBlack,
        faint: Color::BrightBlack,
        accent: Color::Blue,
        on_accent: Color::BrightWhite,
        secure: Color::Green,
        warning: Color::Yellow,
        danger: Color::Red,
        border: Color::BrightBlack,
        selection: Color::Cyan,
    };

    /// The palette for `variant` at a terminal color depth: truecolor (BMUX
    /// reduces it for 256-color terminals), or ANSI colors for 16-color and
    /// monochrome terminals, where near-black RGB surfaces would collapse.
    #[must_use]
    pub const fn new(variant: ThemeVariant, depth: TerminalColorDepth) -> Self {
        match (variant, depth) {
            (ThemeVariant::Dark, TerminalColorDepth::TrueColor | TerminalColorDepth::Ansi256) => {
                Self::DARK
            }
            (ThemeVariant::Light, TerminalColorDepth::TrueColor | TerminalColorDepth::Ansi256) => {
                Self::LIGHT
            }
            (ThemeVariant::Dark, _) => Self::DARK_ANSI,
            (ThemeVariant::Light, _) => Self::LIGHT_ANSI,
        }
    }
}

/// Styles of a one-row text input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputStyles {
    /// Typed text.
    pub text: Style,
    /// Placeholder text of an empty input.
    pub placeholder: Style,
    /// Selected text.
    pub selection: Style,
    /// The input's fill.
    pub background: Style,
}

/// Styles of the browser chrome, built from a [`ChromePalette`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromeTheme {
    /// Light or dark.
    pub variant: ThemeVariant,
    /// The colors.
    pub palette: ChromePalette,
}

impl Default for ChromeTheme {
    fn default() -> Self {
        Self::new(ThemeVariant::Dark, TerminalColorDepth::TrueColor)
    }
}

impl ChromeTheme {
    /// The chrome theme for `variant` at a terminal color depth.
    #[must_use]
    pub const fn new(variant: ThemeVariant, depth: TerminalColorDepth) -> Self {
        Self {
            variant,
            palette: ChromePalette::new(variant, depth),
        }
    }

    const fn on(&self, background: Color) -> Style {
        Style::new().fg(self.palette.text).bg(background)
    }

    /// The tab strip.
    #[must_use]
    pub const fn strip(&self) -> Style {
        self.on(self.palette.strip)
    }

    /// The toolbar (and the active tab).
    #[must_use]
    pub const fn toolbar(&self) -> Style {
        self.on(self.palette.toolbar)
    }

    /// Floating surfaces: popups, the find bar, bubbles and toasts.
    #[must_use]
    pub const fn raised(&self) -> Style {
        self.on(self.palette.raised)
    }

    /// Secondary text on `background`.
    #[must_use]
    pub const fn muted_on(&self, background: Color) -> Style {
        Style::new().fg(self.palette.muted).bg(background)
    }

    /// Accent text on `background`.
    #[must_use]
    pub const fn accent_on(&self, background: Color) -> Style {
        Style::new().fg(self.palette.accent).bg(background)
    }

    /// The tab bar's styles: inactive tabs sit on the strip, the active tab on
    /// the toolbar's surface.
    #[must_use]
    pub const fn tab_bar(&self) -> TabBarStyles {
        let palette = self.palette;
        TabBarStyles {
            normal: Style::new().fg(palette.muted).bg(palette.strip),
            selected: Style::new()
                .fg(palette.text)
                .bg(palette.toolbar)
                .add_modifier(Modifier::BOLD),
            focused: Style::new(),
            hovered: Style::new().fg(palette.text).bg(palette.tab_hover),
            pressed: Style::new().fg(palette.text).bg(palette.hover),
            disabled: Style::new()
                .fg(palette.faint)
                .bg(palette.strip)
                .add_modifier(Modifier::ITALIC),
            separator: Style::new().fg(palette.faint).bg(palette.strip),
        }
    }

    /// Toolbar button styles on `background`.
    #[must_use]
    pub const fn buttons_on(&self, background: Color) -> ButtonStyles {
        let palette = self.palette;
        ButtonStyles {
            normal: Style::new().fg(palette.text).bg(background),
            focused: Style::new().fg(palette.accent).bg(background),
            hovered: Style::new().fg(palette.text).bg(palette.hover),
            pressed: Style::new().fg(palette.text).bg(palette.pressed),
            disabled: Style::new().fg(palette.faint).bg(background),
        }
    }

    /// The omnibox well.
    #[must_use]
    pub const fn omnibox(&self, focused: bool) -> Style {
        self.on(if focused {
            self.palette.omnibox_focus
        } else {
            self.palette.omnibox
        })
    }

    /// A rounded cap of a well or pill on `outside`: the glyph's foreground
    /// is the pill, its background what surrounds it.
    #[must_use]
    pub const fn cap(&self, pill: Color, outside: Color) -> Style {
        Style::new().fg(pill).bg(outside)
    }

    /// The thin line under the toolbar: its track, and the moving pulse
    /// while a page loads.
    #[must_use]
    pub const fn progress(&self) -> ProgressBarStyles {
        let palette = self.palette;
        let track = Style::new().fg(palette.toolbar);
        ProgressBarStyles {
            filled: Style::new().fg(palette.accent),
            empty: track,
            label: track,
            complete: Style::new().fg(palette.accent),
            indeterminate: Style::new().fg(palette.accent),
            background: Style::new(),
        }
    }

    /// Text input styles on `background`.
    #[must_use]
    pub const fn input(&self, background: Color) -> InputStyles {
        let palette = self.palette;
        InputStyles {
            text: Style::new().fg(palette.text).bg(background),
            placeholder: Style::new().fg(palette.muted).bg(background),
            selection: Style::new().fg(palette.text).bg(palette.selection),
            background: Style::new().bg(background),
        }
    }

    /// Rows of popup lists (omnibox suggestions, the menu).
    #[must_use]
    pub fn list(&self) -> SelectableListStyles {
        let palette = self.palette;
        let row = Style::new().fg(palette.text).bg(palette.raised);
        let selected = Style::new().fg(palette.text).bg(palette.selection);
        SelectableListStyles {
            background: row,
            normal: row,
            selected,
            focused: selected,
            hovered: Style::new().fg(palette.text).bg(palette.hover),
            pressed: Style::new().fg(palette.text).bg(palette.pressed),
            disabled: Style::new().fg(palette.muted).bg(palette.raised),
            ..SelectableListStyles::default()
        }
    }

    /// The border of floating panels.
    #[must_use]
    pub const fn border(&self) -> Style {
        Style::new().fg(self.palette.border).bg(self.palette.raised)
    }

    /// Toast styles.
    #[must_use]
    pub fn toasts(&self) -> ToastStackStyles {
        let palette = self.palette;
        let surface = Style::new().bg(palette.raised);
        let title = |color| {
            Style::new()
                .fg(color)
                .bg(palette.raised)
                .add_modifier(Modifier::BOLD)
        };
        ToastStackStyles {
            default: title(palette.text),
            info: title(palette.accent),
            success: title(palette.secure),
            warning: title(palette.warning),
            error: title(palette.danger),
            body: Style::new().fg(palette.text).bg(palette.raised),
            close: Style::new().fg(palette.muted).bg(palette.raised),
            border: Style::new().fg(palette.border).bg(palette.raised),
            surface,
        }
    }

    /// Modal frames (help, about, confirmation).
    #[must_use]
    pub const fn modal(&self) -> ModalTheme {
        let palette = self.palette;
        ModalTheme {
            background: Style::new().fg(palette.text).bg(palette.raised),
            border: Style::new().fg(palette.border).bg(palette.raised),
            title: Style::new()
                .fg(palette.accent)
                .bg(palette.raised)
                .add_modifier(Modifier::BOLD),
            text: Style::new().fg(palette.text).bg(palette.raised),
            muted: Style::new().fg(palette.muted).bg(palette.raised),
            focused: Style::new()
                .fg(palette.on_accent)
                .bg(palette.accent)
                .add_modifier(Modifier::BOLD),
            scrim: None,
        }
    }
}
