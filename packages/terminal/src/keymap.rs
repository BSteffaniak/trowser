//! Configurable interactive key bindings built on `bmux_keyboard`.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

use bmux_keyboard::{KeyCode, KeyStroke, Modifiers, parse_key_stroke};

/// Browser commands that can be bound to keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyAction {
    /// Exit trowser.
    Quit,
    /// Scroll down one line.
    ScrollDown,
    /// Scroll up one line.
    ScrollUp,
    /// Scroll down one viewport.
    PageDown,
    /// Scroll up one viewport.
    PageUp,
    /// Jump to the top of the document.
    Top,
    /// Jump to the bottom of the document.
    Bottom,
    /// Cycle the semantic render mode.
    CycleRenderMode,
    /// Open the URL prompt.
    OpenUrl,
    /// Open the in-document search prompt.
    Search,
    /// Jump to the next search match.
    SearchNext,
    /// Jump to the previous search match.
    SearchPrevious,
    /// Focus the next link or control.
    NextAction,
    /// Focus the previous link or control.
    PreviousAction,
    /// Activate the focused link or control.
    Activate,
    /// Label the visible links and controls for activation by typing.
    FollowHint,
    /// Close the active tab.
    CloseTab,
    /// Ask to close every tab.
    CloseAllTabs,
    /// Navigate back.
    Back,
    /// Navigate forward.
    Forward,
    /// Reload the page.
    Reload,
    /// Switch to the next tab.
    NextTab,
    /// Switch to the previous tab.
    PreviousTab,
    /// Show or hide the key reference.
    ToggleHelp,
    /// Open a new tab, with the omnibox focused.
    NewTab,
    /// Open the browser menu.
    OpenMenu,
    /// Show (or leave) the print preview: the page laid out on paper.
    PrintPreview,
    /// Show (or hide) what the page's scripts logged.
    PageConsole,
    /// Switch to tab 1 to 8, or to the last tab (9).
    SelectTab(u8),
}

impl KeyAction {
    /// Every bindable action.
    pub const ALL: [Self; 37] = [
        Self::Quit,
        Self::ScrollDown,
        Self::ScrollUp,
        Self::PageDown,
        Self::PageUp,
        Self::Top,
        Self::Bottom,
        Self::CycleRenderMode,
        Self::OpenUrl,
        Self::Search,
        Self::SearchNext,
        Self::SearchPrevious,
        Self::NextAction,
        Self::PreviousAction,
        Self::Activate,
        Self::FollowHint,
        Self::CloseTab,
        Self::CloseAllTabs,
        Self::Back,
        Self::Forward,
        Self::Reload,
        Self::NextTab,
        Self::PreviousTab,
        Self::ToggleHelp,
        Self::NewTab,
        Self::OpenMenu,
        Self::PrintPreview,
        Self::PageConsole,
        Self::SelectTab(1),
        Self::SelectTab(2),
        Self::SelectTab(3),
        Self::SelectTab(4),
        Self::SelectTab(5),
        Self::SelectTab(6),
        Self::SelectTab(7),
        Self::SelectTab(8),
        Self::SelectTab(9),
    ];

    /// Config name used in the `[keys]` table.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::ScrollDown => "scroll_down",
            Self::ScrollUp => "scroll_up",
            Self::PageDown => "page_down",
            Self::PageUp => "page_up",
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::CycleRenderMode => "cycle_render_mode",
            Self::OpenUrl => "open_url",
            Self::Search => "search",
            Self::SearchNext => "search_next",
            Self::SearchPrevious => "search_previous",
            Self::NextAction => "next_action",
            Self::PreviousAction => "previous_action",
            Self::Activate => "activate",
            Self::FollowHint => "follow_hint",
            Self::CloseTab => "close_tab",
            Self::CloseAllTabs => "close_all_tabs",
            Self::Back => "back",
            Self::Forward => "forward",
            Self::Reload => "reload",
            Self::NextTab => "next_tab",
            Self::PreviousTab => "previous_tab",
            Self::ToggleHelp => "toggle_help",
            Self::NewTab => "new_tab",
            Self::OpenMenu => "open_menu",
            Self::PrintPreview => "print_preview",
            Self::PageConsole => "page_console",
            Self::SelectTab(1) => "select_tab_1",
            Self::SelectTab(2) => "select_tab_2",
            Self::SelectTab(3) => "select_tab_3",
            Self::SelectTab(4) => "select_tab_4",
            Self::SelectTab(5) => "select_tab_5",
            Self::SelectTab(6) => "select_tab_6",
            Self::SelectTab(7) => "select_tab_7",
            Self::SelectTab(8) => "select_tab_8",
            Self::SelectTab(_) => "select_last_tab",
        }
    }

    /// What the action does, as shown in the key reference.
    #[must_use]
    pub const fn hint_label(self) -> &'static str {
        match self {
            Self::Quit => "Quit",
            Self::ScrollDown => "Scroll down",
            Self::ScrollUp => "Scroll up",
            Self::PageDown => "Page down",
            Self::PageUp => "Page up",
            Self::Top => "Top of page",
            Self::Bottom => "Bottom of page",
            Self::CycleRenderMode => "Switch render mode",
            Self::OpenUrl => "Edit the address",
            Self::Search => "Find in page",
            Self::SearchNext => "Next match",
            Self::SearchPrevious => "Previous match",
            Self::NextAction => "Focus next link",
            Self::PreviousAction => "Focus previous link",
            Self::Activate => "Open focused link",
            Self::FollowHint => "Follow a link by its hint",
            Self::CloseTab => "Close tab",
            Self::CloseAllTabs => "Close all tabs",
            Self::Back => "Back",
            Self::Forward => "Forward",
            Self::Reload => "Reload",
            Self::NextTab => "Next tab",
            Self::PreviousTab => "Previous tab",
            Self::ToggleHelp => "Keyboard shortcuts",
            Self::NewTab => "New tab",
            Self::OpenMenu => "Menu",
            Self::PrintPreview => "Print preview",
            Self::PageConsole => "Page console",
            Self::SelectTab(9..) => "Last tab",
            Self::SelectTab(_) => "Switch to tab",
        }
    }

    /// The section of the key reference the action is listed in.
    #[must_use]
    pub const fn group(self) -> KeyGroup {
        match self {
            Self::OpenUrl
            | Self::Back
            | Self::Forward
            | Self::Reload
            | Self::Activate
            | Self::FollowHint
            | Self::NextAction
            | Self::PreviousAction => KeyGroup::Navigate,
            Self::ScrollDown
            | Self::ScrollUp
            | Self::PageDown
            | Self::PageUp
            | Self::Top
            | Self::Bottom
            | Self::Search
            | Self::SearchNext
            | Self::SearchPrevious => KeyGroup::Page,
            Self::NewTab
            | Self::CloseTab
            | Self::CloseAllTabs
            | Self::NextTab
            | Self::PreviousTab
            | Self::SelectTab(_) => KeyGroup::Tabs,
            Self::CycleRenderMode
            | Self::ToggleHelp
            | Self::OpenMenu
            | Self::PrintPreview
            | Self::PageConsole
            | Self::Quit => KeyGroup::Browser,
        }
    }

    const fn default_keys(self) -> &'static [&'static str] {
        match self {
            Self::Quit => &["q"],
            Self::ScrollDown => &["j", "down"],
            Self::ScrollUp => &["k", "up"],
            Self::PageDown => &["pagedown", "space"],
            Self::PageUp => &["pageup"],
            Self::Top => &["g", "home"],
            Self::Bottom => &["shift+g", "end"],
            Self::CycleRenderMode => &["m"],
            Self::OpenUrl => &["o", "ctrl+l", "f6"],
            Self::Search => &["/", "ctrl+f"],
            Self::SearchNext => &["n"],
            Self::SearchPrevious => &["shift+n"],
            Self::NextAction => &["tab", "a"],
            Self::PreviousAction => &["shift+tab", "shift+a"],
            Self::Activate => &["enter"],
            Self::FollowHint => &["f"],
            Self::CloseTab => &["x", "ctrl+w"],
            Self::CloseAllTabs => &["shift+x"],
            Self::Back => &["b", "left", "alt+left"],
            Self::Forward => &["shift+f", "right", "alt+right"],
            Self::Reload => &["r", "ctrl+r", "f5"],
            Self::NextTab => &["shift+k", "]", "ctrl+tab", "ctrl+pagedown"],
            Self::PreviousTab => &["shift+j", "[", "ctrl+shift+tab", "ctrl+pageup"],
            Self::ToggleHelp => &["?", "f1"],
            Self::NewTab => &["t", "ctrl+t"],
            Self::OpenMenu => &["f10"],
            Self::PrintPreview => &["p", "ctrl+p"],
            Self::PageConsole => &["f12"],
            Self::SelectTab(1) => &["alt+1", "ctrl+1"],
            Self::SelectTab(2) => &["alt+2", "ctrl+2"],
            Self::SelectTab(3) => &["alt+3", "ctrl+3"],
            Self::SelectTab(4) => &["alt+4", "ctrl+4"],
            Self::SelectTab(5) => &["alt+5", "ctrl+5"],
            Self::SelectTab(6) => &["alt+6", "ctrl+6"],
            Self::SelectTab(7) => &["alt+7", "ctrl+7"],
            Self::SelectTab(8) => &["alt+8", "ctrl+8"],
            Self::SelectTab(_) => &["alt+9", "ctrl+9"],
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.name() == name)
    }
}

/// Sections of the key reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyGroup {
    /// Moving between pages.
    Navigate,
    /// Moving within a page.
    Page,
    /// Tabs.
    Tabs,
    /// The browser itself.
    Browser,
}

impl KeyGroup {
    /// Every group in display order.
    pub const ALL: [Self; 4] = [Self::Navigate, Self::Page, Self::Tabs, Self::Browser];

    /// Section title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Navigate => "Navigate",
            Self::Page => "Page",
            Self::Tabs => "Tabs",
            Self::Browser => "Browser",
        }
    }
}

/// One row of the key reference: an action and every key bound to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyReference {
    /// The action.
    pub action: KeyAction,
    /// Labels of its keys, most memorable first.
    pub keys: Vec<String>,
}

/// Invalid `[keys]` configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapError(String);

impl fmt::Display for KeymapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid key binding: {}", self.0)
    }
}

impl std::error::Error for KeymapError {}

/// Resolved key bindings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bindings: BTreeMap<KeyStroke, KeyAction>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::defaults()
    }
}

impl Keymap {
    /// Built-in bindings.
    ///
    /// # Panics
    ///
    /// Never in practice: built-in key strings are constants covered by tests.
    #[must_use]
    pub fn defaults() -> Self {
        let mut bindings = BTreeMap::new();
        for action in KeyAction::ALL {
            for key in action.default_keys() {
                let stroke = parse_key_stroke(key).expect("built-in key binding parses");
                bindings.insert(normalize(stroke), action);
            }
        }
        Self { bindings }
    }

    /// Built-in bindings with config overrides applied.
    ///
    /// Each listed action replaces all of its default strokes (an empty list
    /// unbinds it). An overridden stroke takes precedence over a default
    /// binding of the same stroke.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown action names, unparsable strokes, or one
    /// stroke assigned to two overridden actions.
    pub fn with_overrides(overrides: &BTreeMap<String, Vec<String>>) -> Result<Self, KeymapError> {
        let overridden = overrides
            .iter()
            .map(|(name, keys)| {
                KeyAction::from_name(name)
                    .map(|action| (action, name, keys))
                    .ok_or_else(|| KeymapError(format!("unknown action '{name}' in [keys]")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut keymap = Self::defaults();
        keymap.bindings.retain(|_, action| {
            !overridden
                .iter()
                .any(|(overridden, _, _)| overridden == action)
        });
        let mut assigned = BTreeMap::<KeyStroke, KeyAction>::new();
        for (action, name, keys) in overridden {
            for key in keys {
                let stroke = parse_key_stroke(key)
                    .map(normalize)
                    .map_err(|error| KeymapError(format!("{name} = '{key}': {error}")))?;
                if let Some(existing) = assigned.insert(stroke, action)
                    && existing != action
                {
                    return Err(KeymapError(format!(
                        "'{key}' is bound to both {} and {name}",
                        existing.name()
                    )));
                }
                keymap.bindings.insert(stroke, action);
            }
        }
        Ok(keymap)
    }

    /// Action bound to a terminal key stroke.
    #[must_use]
    pub fn resolve(&self, stroke: KeyStroke) -> Option<KeyAction> {
        self.bindings.get(&normalize(stroke)).copied()
    }

    /// Display label for the first stroke bound to `action` (plain keys
    /// before modified ones).
    #[must_use]
    pub fn key_label(&self, action: KeyAction) -> Option<String> {
        self.key_labels(action).into_iter().next()
    }

    /// Display labels of every stroke bound to `action`: plain keys first,
    /// then by modifier count.
    #[must_use]
    pub fn key_labels(&self, action: KeyAction) -> Vec<String> {
        let mut strokes = self
            .bindings
            .iter()
            .filter(|(_, bound)| **bound == action)
            .map(|(stroke, _)| {
                let modifiers = stroke.modifiers;
                let modified = u8::from(modifiers.ctrl)
                    + u8::from(modifiers.alt)
                    + u8::from(modifiers.super_key);
                let named = u8::from(!matches!(stroke.key, KeyCode::Char(_)));
                (modified, named, format_stroke(*stroke))
            })
            .collect::<Vec<_>>();
        strokes.sort();
        strokes.into_iter().map(|(_, _, label)| label).collect()
    }

    /// The key reference: every bound action with its keys, grouped. Tab
    /// numbers fold into one row.
    #[must_use]
    pub fn reference(&self) -> Vec<(KeyGroup, Vec<KeyReference>)> {
        KeyGroup::ALL
            .into_iter()
            .map(|group| {
                let rows = KeyAction::ALL
                    .into_iter()
                    .filter(|action| action.group() == group)
                    .filter(|action| !matches!(action, KeyAction::SelectTab(2..=8)))
                    .filter_map(|action| {
                        let mut keys = self.key_labels(action);
                        if action == KeyAction::SelectTab(1) {
                            keys = keys
                                .into_iter()
                                .map(|key| key.replace('1', "1…8"))
                                .collect();
                        }
                        (!keys.is_empty()).then_some(KeyReference { action, keys })
                    })
                    .collect::<Vec<_>>();
                (group, rows)
            })
            .filter(|(_, rows)| !rows.is_empty())
            .collect()
    }
}

/// Canonical stroke form: letters carry case as `shift`, and shift is implied
/// (dropped) for other printable characters such as `?` or `/`.
const fn normalize(stroke: KeyStroke) -> KeyStroke {
    let KeyStroke { key, mut modifiers } = stroke;
    let key = match key {
        KeyCode::Char(ch) if ch.is_ascii_uppercase() => {
            modifiers.shift = true;
            KeyCode::Char(ch.to_ascii_lowercase())
        }
        KeyCode::Char(ch) if !ch.is_ascii_alphabetic() => {
            modifiers.shift = false;
            key
        }
        other => other,
    };
    KeyStroke::with_modifiers(key, modifiers)
}

fn format_stroke(stroke: KeyStroke) -> String {
    let KeyStroke { key, modifiers } = stroke;
    let mut label = String::new();
    let Modifiers {
        ctrl,
        alt,
        shift,
        super_key,
        hyper,
        meta,
    } = modifiers;
    for (enabled, prefix) in [
        (ctrl, "Ctrl-"),
        (alt, "Alt-"),
        (super_key, "Super-"),
        (hyper, "Hyper-"),
        (meta, "Meta-"),
    ] {
        if enabled {
            label.push_str(prefix);
        }
    }
    match key {
        KeyCode::Char(ch) if shift && ch.is_ascii_lowercase() => {
            label.push(ch.to_ascii_uppercase());
            return label;
        }
        _ if shift => label.push_str("Shift-"),
        _ => {}
    }
    match key {
        KeyCode::Char(ch) if label.is_empty() => label.push(ch),
        KeyCode::Char(ch) => label.push(ch.to_ascii_uppercase()),
        KeyCode::F(number) => {
            let _ = write!(label, "F{number}");
        }
        KeyCode::Enter => label.push_str("Enter"),
        KeyCode::Tab => label.push_str("Tab"),
        KeyCode::Backspace => label.push_str("Bksp"),
        KeyCode::Delete => label.push_str("Del"),
        KeyCode::Escape => label.push_str("Esc"),
        KeyCode::Space => label.push_str("Space"),
        KeyCode::Up => label.push('↑'),
        KeyCode::Down => label.push('↓'),
        KeyCode::Left => label.push('←'),
        KeyCode::Right => label.push('→'),
        KeyCode::Home => label.push_str("Home"),
        KeyCode::End => label.push_str("End"),
        KeyCode::PageUp => label.push_str("PgUp"),
        KeyCode::PageDown => label.push_str("PgDn"),
        KeyCode::Insert => label.push_str("Ins"),
    }
    label
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};

    use super::{KeyAction, Keymap};

    const SHIFT: Modifiers = Modifiers {
        shift: true,
        ..Modifiers::NONE
    };

    #[test]
    fn defaults_resolve_letters_case_and_shifted_symbols() {
        let keymap = Keymap::defaults();

        assert_eq!(
            keymap.resolve(KeyStroke::simple(KeyCode::Char('j'))),
            Some(KeyAction::ScrollDown)
        );
        // Terminals report shifted letters either as uppercase or with shift.
        assert_eq!(
            keymap.resolve(KeyStroke::simple(KeyCode::Char('G'))),
            Some(KeyAction::Bottom)
        );
        assert_eq!(
            keymap.resolve(KeyStroke::with_modifiers(KeyCode::Char('g'), SHIFT)),
            Some(KeyAction::Bottom)
        );
        assert_eq!(
            keymap.resolve(KeyStroke::with_modifiers(KeyCode::Char('?'), SHIFT)),
            Some(KeyAction::ToggleHelp)
        );
        assert_eq!(
            keymap.resolve(KeyStroke::with_modifiers(KeyCode::Tab, SHIFT)),
            Some(KeyAction::PreviousAction)
        );
        assert_eq!(
            keymap.resolve(KeyStroke::simple(KeyCode::Char('f'))),
            Some(KeyAction::FollowHint)
        );
        assert_eq!(
            keymap.resolve(KeyStroke::simple(KeyCode::Char(']'))),
            Some(KeyAction::NextTab)
        );
    }

    #[test]
    fn overrides_replace_defaults_and_take_precedence() {
        let overrides = BTreeMap::from([
            (
                "reload".to_string(),
                vec!["ctrl+r".to_string(), "j".to_string()],
            ),
            ("quit".to_string(), Vec::new()),
        ]);

        let keymap = Keymap::with_overrides(&overrides).expect("valid overrides");

        assert_eq!(keymap.resolve(KeyStroke::simple(KeyCode::Char('r'))), None);
        assert_eq!(
            keymap.resolve(KeyStroke::simple(KeyCode::Char('j'))),
            Some(KeyAction::Reload)
        );
        assert_eq!(
            keymap.resolve(KeyStroke::simple(KeyCode::Down)),
            Some(KeyAction::ScrollDown)
        );
        assert_eq!(keymap.resolve(KeyStroke::simple(KeyCode::Char('q'))), None);
        assert_eq!(keymap.key_label(KeyAction::Reload).as_deref(), Some("j"));
        assert_eq!(keymap.key_labels(KeyAction::Reload), ["j", "Ctrl-R"]);
    }

    #[test]
    fn rejects_unknown_actions_bad_keys_and_override_conflicts() {
        let unknown = BTreeMap::from([("teleport".to_string(), vec!["t".to_string()])]);
        assert!(Keymap::with_overrides(&unknown).is_err());

        let bad = BTreeMap::from([("reload".to_string(), vec!["hyperdrive+r".to_string()])]);
        assert!(Keymap::with_overrides(&bad).is_err());

        let conflict = BTreeMap::from([
            ("reload".to_string(), vec!["ctrl+r".to_string()]),
            ("back".to_string(), vec!["ctrl+r".to_string()]),
        ]);
        let error = Keymap::with_overrides(&conflict).expect_err("conflict rejected");
        assert!(error.to_string().contains("ctrl+r"));
    }

    #[test]
    fn browser_standard_keys_are_bound() {
        let keymap = Keymap::defaults();
        let ctrl = |ch| {
            KeyStroke::with_modifiers(
                KeyCode::Char(ch),
                Modifiers {
                    ctrl: true,
                    ..Modifiers::NONE
                },
            )
        };
        let alt = |key| {
            KeyStroke::with_modifiers(
                key,
                Modifiers {
                    alt: true,
                    ..Modifiers::NONE
                },
            )
        };
        assert_eq!(keymap.resolve(ctrl('t')), Some(KeyAction::NewTab));
        assert_eq!(keymap.resolve(ctrl('w')), Some(KeyAction::CloseTab));
        assert_eq!(keymap.resolve(ctrl('l')), Some(KeyAction::OpenUrl));
        assert_eq!(keymap.resolve(ctrl('f')), Some(KeyAction::Search));
        assert_eq!(keymap.resolve(ctrl('r')), Some(KeyAction::Reload));
        assert_eq!(keymap.resolve(ctrl('3')), Some(KeyAction::SelectTab(3)));
        assert_eq!(
            keymap.resolve(alt(KeyCode::Char('9'))),
            Some(KeyAction::SelectTab(9))
        );
        assert_eq!(keymap.resolve(alt(KeyCode::Left)), Some(KeyAction::Back));
        assert_eq!(
            keymap.resolve(alt(KeyCode::Right)),
            Some(KeyAction::Forward)
        );
        assert_eq!(
            keymap.resolve(KeyStroke::simple(KeyCode::F(5))),
            Some(KeyAction::Reload)
        );
        assert_eq!(
            keymap.resolve(KeyStroke::with_modifiers(
                KeyCode::Tab,
                Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Modifiers::NONE
                }
            )),
            Some(KeyAction::PreviousTab)
        );
        // Every action has a distinct config name.
        let names = KeyAction::ALL
            .iter()
            .map(|action| action.name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(names.len(), KeyAction::ALL.len());
    }

    #[test]
    fn reference_lists_plain_keys_first_and_folds_tab_numbers() {
        let reference = Keymap::defaults().reference();
        let rows = reference
            .iter()
            .flat_map(|(_, rows)| rows)
            .collect::<Vec<_>>();
        let keys = |action| {
            rows.iter()
                .find(|row| row.action == action)
                .map_or_else(Vec::new, |row| row.keys.clone())
        };
        assert_eq!(keys(KeyAction::OpenUrl), ["o", "F6", "Ctrl-L"]);
        assert_eq!(keys(KeyAction::Bottom), ["G", "End"]);
        assert_eq!(keys(KeyAction::SelectTab(1)), ["Alt-1…8", "Ctrl-1…8"]);
        assert!(
            rows.iter()
                .all(|row| !matches!(row.action, KeyAction::SelectTab(2)))
        );
        assert_eq!(reference[0].0, super::KeyGroup::Navigate);
    }
}
