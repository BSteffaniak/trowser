//! Icon glyphs of the browser chrome, in three sets: Unicode symbols that
//! common terminal fonts carry, Nerd Font icons, and plain ASCII.

/// Which glyphs the chrome draws.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IconSet {
    /// Unicode symbols found in common terminal fonts.
    #[default]
    Unicode,
    /// Nerd Font icons.
    Nerd,
    /// Plain ASCII.
    Ascii,
}

/// The glyphs of one [`IconSet`]. Every glyph is one cell wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Icons {
    /// Navigate back.
    pub back: &'static str,
    /// Navigate forward.
    pub forward: &'static str,
    /// Reload.
    pub reload: &'static str,
    /// Stop loading.
    pub stop: &'static str,
    /// Open a new tab.
    pub new_tab: &'static str,
    /// Close a tab, a toast or a panel.
    pub close: &'static str,
    /// The menu button.
    pub menu: &'static str,
    /// An `https` page.
    pub secure: &'static str,
    /// An `http` page.
    pub insecure: &'static str,
    /// A local file.
    pub file: &'static str,
    /// Any other page (`about:`, `data:`).
    pub page: &'static str,
    /// Search input in the omnibox.
    pub search: &'static str,
    /// A suggestion from history.
    pub history: &'static str,
    /// A suggestion that switches to an open tab.
    pub tab: &'static str,
    /// Previous match.
    pub previous: &'static str,
    /// Next match.
    pub next: &'static str,
    /// Tabs hidden to the left of the strip.
    pub more_left: &'static str,
    /// Tabs hidden to the right of the strip.
    pub more_right: &'static str,
    /// Visual render mode.
    pub visual: &'static str,
    /// Reader render mode.
    pub reader: &'static str,
    /// Page render mode.
    pub page_mode: &'static str,
    /// Spinner frames while loading.
    pub spinner: &'static [&'static str],
}

impl Icons {
    /// Unicode glyphs.
    pub const UNICODE: Self = Self {
        back: "←",
        forward: "→",
        reload: "↻",
        stop: "✕",
        new_tab: "+",
        close: "×",
        menu: "⋮",
        secure: "●",
        insecure: "▲",
        file: "■",
        page: "○",
        search: "⌕",
        history: "↺",
        tab: "⇥",
        previous: "↑",
        next: "↓",
        more_left: "‹",
        more_right: "›",
        visual: "◧",
        reader: "≡",
        page_mode: "▤",
        spinner: &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
    };

    /// Nerd Font glyphs (Font Awesome code points).
    pub const NERD: Self = Self {
        back: "\u{f060}",
        forward: "\u{f061}",
        reload: "\u{f021}",
        stop: "\u{f00d}",
        new_tab: "\u{f067}",
        close: "\u{f00d}",
        menu: "\u{f142}",
        secure: "\u{f023}",
        insecure: "\u{f09c}",
        file: "\u{f15b}",
        page: "\u{f0ac}",
        search: "\u{f002}",
        history: "\u{f1da}",
        tab: "\u{f2d2}",
        previous: "\u{f077}",
        next: "\u{f078}",
        more_left: "\u{f104}",
        more_right: "\u{f105}",
        visual: "\u{f03e}",
        reader: "\u{f02d}",
        page_mode: "\u{f15c}",
        spinner: &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
    };

    /// ASCII glyphs.
    pub const ASCII: Self = Self {
        back: "<",
        forward: ">",
        reload: "R",
        stop: "X",
        new_tab: "+",
        close: "x",
        menu: "=",
        secure: "*",
        insecure: "!",
        file: "#",
        page: "o",
        search: "?",
        history: "h",
        tab: "t",
        previous: "^",
        next: "v",
        more_left: "<",
        more_right: ">",
        visual: "V",
        reader: "R",
        page_mode: "P",
        spinner: &["|", "/", "-", "\\"],
    };

    /// The glyphs of `set`.
    #[must_use]
    pub const fn new(set: IconSet) -> Self {
        match set {
            IconSet::Unicode => Self::UNICODE,
            IconSet::Nerd => Self::NERD,
            IconSet::Ascii => Self::ASCII,
        }
    }

    /// The spinner frame `elapsed_ms` into an animation of 80 ms frames.
    #[must_use]
    pub fn spinner_frame(&self, elapsed_ms: u128) -> &'static str {
        let frames = self.spinner.len().max(1);
        let index = usize::try_from(elapsed_ms / 80).unwrap_or(0) % frames;
        self.spinner.get(index).copied().unwrap_or(" ")
    }
}

impl Default for Icons {
    fn default() -> Self {
        Self::UNICODE
    }
}

#[cfg(test)]
mod tests {
    use bmux_tui::text_width::display_width;

    use super::{IconSet, Icons};

    #[test]
    fn every_glyph_is_one_cell() {
        for set in [IconSet::Unicode, IconSet::Nerd, IconSet::Ascii] {
            let icons = Icons::new(set);
            let glyphs = [
                icons.back,
                icons.forward,
                icons.reload,
                icons.stop,
                icons.new_tab,
                icons.close,
                icons.menu,
                icons.secure,
                icons.insecure,
                icons.file,
                icons.page,
                icons.search,
                icons.history,
                icons.tab,
                icons.previous,
                icons.next,
                icons.more_left,
                icons.more_right,
                icons.visual,
                icons.reader,
                icons.page_mode,
            ];
            for glyph in glyphs.iter().chain(icons.spinner) {
                assert_eq!(display_width(glyph), 1, "{set:?} {glyph:?}");
            }
        }
        assert!(Icons::ASCII.back.is_ascii());
    }
}
