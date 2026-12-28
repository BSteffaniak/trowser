//! Browser chrome state and input: the omnibox, the find bar, the tab strip
//! and toolbar controls, the menu, modal panels, toasts and the pointer.
//!
//! Every pointer decision uses [`ChromeGeometry`], the same geometry the
//! renderer paints from.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use bmux_keyboard::KeyCode;
use bmux_text_edit::{SelectionMode, TextEditBuffer, TextMotion};
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::Point;
use bmux_tui::prelude::{TrailingAlign, TrailingPlacement};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::{display_width, truncate_to_display_width};
use bmux_tui_components::completion::{
    CompletionCommand, CompletionInteraction, CompletionState, CompletionStatus,
};
use bmux_tui_components::menu::{Menu, MenuItem, MenuOutcome, MenuPolicy, MenuState};
use bmux_tui_components::selectable_list::SelectableListItem;
use bmux_tui_components::text_input::{TextInputControl, TextInputOutcome, TextInputState};
use bmux_tui_components::toast_stack::ToastSeverity;
use bmux_tui_runtime::{Command, CommandKey, SubscriptionKey, Update};
use trowser_session_models::TabBackend;

use super::{BrowserAction, BrowserMessage, BrowserProgram, PROMPT_POLICY, loading_subscription};
use crate::RenderMode;
use crate::icons::{IconSet, Icons};
use crate::items::Focus;
use crate::keymap::KeyAction;
use crate::layout::{ChromeGeometry, ChromeModel, ChromeTarget};
use crate::omnibox::{Suggestion, SuggestionAction, SuggestionKind, chrome_text, resolve_input};
use crate::theme::ChromeTheme;

/// Search URL used until the configuration provides one.
pub const DEFAULT_SEARCH_URL: &str = "https://lite.duckduckgo.com/lite/?q={}";

/// How long a notice stays.
const TOAST_DURATION: Duration = Duration::from_secs(4);
/// How long an error, or a notice of more than a line, stays.
const LONG_TOAST_DURATION: Duration = Duration::from_secs(8);
/// The toast slot of [`trowser_render::SemanticPage::notice`].
const PAGE_NOTICE: &str = "page";
/// Most toasts kept at once.
const MAX_TOASTS: usize = 3;

/// Chrome appearance and behavior from the configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiOptions {
    /// Colors.
    pub theme: ChromeTheme,
    /// Glyphs.
    pub icons: IconSet,
    /// Search URL with `{}` for the query.
    pub search_url: String,
}

impl Default for UiOptions {
    fn default() -> Self {
        Self {
            theme: ChromeTheme::default(),
            icons: IconSet::Unicode,
            search_url: DEFAULT_SEARCH_URL.to_string(),
        }
    }
}

/// The omnibox while it is being edited.
#[derive(Debug, Default)]
pub struct OmniboxState {
    /// Whether the omnibox has keyboard focus.
    pub editing: bool,
    /// Whether Enter opens a new tab (Ctrl-T) rather than navigating the
    /// active one.
    pub new_tab: bool,
    /// The text being edited.
    pub input: RefCell<TextInputState>,
    /// Suggestion selection.
    pub completion: CompletionState,
    /// Suggestions for the current text.
    pub suggestions: Vec<Suggestion>,
    /// Whether the user moved to a suggestion (arrows or pointer), so Enter
    /// accepts it instead of the typed text.
    pub chosen: bool,
}

impl OmniboxState {
    /// The text being edited.
    #[must_use]
    pub fn text(&self) -> String {
        self.input.borrow().buffer().text().to_owned()
    }

    /// The index of the selected suggestion.
    #[must_use]
    pub fn selected(&self) -> Option<usize> {
        let id = self.completion.selected_id()?;
        self.suggestions.iter().position(|item| item.id == id)
    }
}

/// The find bar.
#[derive(Debug, Default)]
pub struct FindState {
    /// Whether the bar is shown.
    pub open: bool,
    /// Whether its input has keyboard focus.
    pub focused: bool,
    /// The query being edited.
    pub input: RefCell<TextInputState>,
}

impl FindState {
    /// Hide the bar (matches stay highlighted until Esc).
    pub const fn close(&mut self) {
        self.open = false;
        self.focused = false;
    }
}

/// What the pointer is over.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PointerState {
    /// The chrome control under the pointer.
    pub hovered: Option<ChromeTarget>,
    /// The chrome control the left button went down on.
    pub pressed: Option<ChromeTarget>,
    /// The URL of the link under the pointer.
    pub link: Option<String>,
}

/// A modal panel over the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    /// The key reference.
    Help,
    /// Version and environment.
    About,
}

/// A transient notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// Stable id.
    pub id: String,
    /// A newer toast in the same slot replaces it.
    pub slot: Option<&'static str>,
    /// The text.
    pub title: String,
    /// More of it, below the title.
    pub body: Option<String>,
    /// Its tone.
    pub severity: ToastSeverity,
    /// When it goes away; `None`: with what it is about.
    pub expires: Option<Instant>,
}

/// Commands of the browser menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuCommand {
    /// Open a new tab.
    NewTab,
    /// Find in the page.
    Find,
    /// Reload.
    Reload,
    /// Show the page in a render mode.
    Mode(RenderMode),
    /// Close the tab.
    CloseTab,
    /// What the page's scripts logged.
    Console,
    /// The key reference.
    Shortcuts,
    /// About trowser.
    About,
    /// Quit.
    Quit,
}

impl MenuCommand {
    const fn label(self) -> &'static str {
        match self {
            Self::NewTab => "New tab",
            Self::Find => "Find in page",
            Self::Reload => "Reload",
            Self::Mode(RenderMode::Visual) => "Visual mode",
            Self::Mode(RenderMode::Reader) => "Reader mode",
            Self::Mode(RenderMode::Page) => "Page mode",
            Self::CloseTab => "Close tab",
            Self::Console => "Page console",
            Self::Shortcuts => "Keyboard shortcuts",
            Self::About => "About trowser",
            Self::Quit => "Quit",
        }
    }

    const fn key_action(self) -> Option<KeyAction> {
        match self {
            Self::NewTab => Some(KeyAction::NewTab),
            Self::Find => Some(KeyAction::Search),
            Self::Reload => Some(KeyAction::Reload),
            Self::CloseTab => Some(KeyAction::CloseTab),
            Self::Console => Some(KeyAction::PageConsole),
            Self::Shortcuts => Some(KeyAction::ToggleHelp),
            Self::Quit => Some(KeyAction::Quit),
            Self::Mode(_) | Self::About => None,
        }
    }
}

/// The browser menu's commands, top to bottom.
#[must_use]
pub const fn menu_commands() -> [MenuCommand; 11] {
    [
        MenuCommand::NewTab,
        MenuCommand::Find,
        MenuCommand::Reload,
        MenuCommand::Mode(RenderMode::Visual),
        MenuCommand::Mode(RenderMode::Reader),
        MenuCommand::Mode(RenderMode::Page),
        MenuCommand::CloseTab,
        MenuCommand::Console,
        MenuCommand::Shortcuts,
        MenuCommand::About,
        MenuCommand::Quit,
    ]
}

/// What the status bubble says and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bubble {
    /// The text.
    pub text: String,
    /// Whether it is a prompt (accented) rather than information.
    pub prompt: bool,
}

fn input_with(text: &str, select: bool) -> TextInputState {
    let mut state = TextInputState::new(TextEditBuffer::from_text(text));
    state.set_single_line(true);
    if select && !text.is_empty() {
        let buffer = state.buffer_mut();
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor_with_selection(TextMotion::End, SelectionMode::Extend);
    }
    state
}

impl BrowserProgram {
    /// Apply chrome appearance and behavior from the configuration.
    pub fn set_ui(&mut self, options: UiOptions) {
        self.chrome_theme = options.theme;
        self.icons = Icons::new(options.icons);
        self.search_url = options.search_url;
    }

    /// Inputs of this frame's chrome geometry.
    #[must_use]
    pub fn chrome_model(&self) -> ChromeModel {
        let ghost = usize::from(self.omnibox.editing && self.omnibox.new_tab);
        let tab_count = self.tabs.len() + ghost;
        let active_tab = if ghost == 1 {
            Some(self.tabs.len())
        } else {
            self.active_tab_index()
        };
        ChromeModel {
            tab_count,
            active_tab,
            engine: self.engine_label(),
            find_open: self.find.open,
            suggestions: if self.omnibox.editing {
                self.omnibox.suggestions.len()
            } else {
                0
            },
            menu_items: self.menu.as_ref().map(|_| menu_commands().len()),
            bubble: self
                .bubble()
                .map(|bubble| u16::try_from(display_width(&bubble.text)).unwrap_or(u16::MAX)),
        }
    }

    /// This frame's chrome geometry, shared by painting and input.
    #[must_use]
    pub fn chrome_geometry(&self) -> ChromeGeometry {
        ChromeGeometry::new(self.terminal_size, &self.chrome_model())
    }

    /// Index of the active tab.
    #[must_use]
    pub fn active_tab_index(&self) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.active)
    }

    /// The engine badge of the active tab.
    #[must_use]
    pub fn engine_label(&self) -> Option<&'static str> {
        let tab = self.tabs.iter().find(|tab| tab.active)?;
        tab.backend.map(|backend| match backend {
            TabBackend::Native => "native",
            TabBackend::Cdp => "chromium",
        })
    }

    /// Whether the active tab can go back (unknown history allows it).
    #[must_use]
    pub fn can_go_back(&self) -> bool {
        self.tabs
            .iter()
            .find(|tab| tab.active)
            .and_then(|tab| tab.history)
            .is_none_or(|history| history.back)
    }

    /// Whether the active tab can go forward (unknown history allows it).
    #[must_use]
    pub fn can_go_forward(&self) -> bool {
        self.tabs
            .iter()
            .find(|tab| tab.active)
            .and_then(|tab| tab.history)
            .is_none_or(|history| history.forward)
    }

    /// Whether a page is loading (a navigation, or a visual link click).
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.loading || self.visual_loading.is_some()
    }

    /// When the current load started.
    #[must_use]
    pub fn loading_since(&self) -> Instant {
        self.visual_loading.unwrap_or(self.loading_started)
    }

    /// What the status bubble shows: a prompt for link hints or typing, the
    /// URL of the link under the pointer or focused, or the page loading.
    #[must_use]
    pub fn bubble(&self) -> Option<Bubble> {
        if self.prompt.is_some() || self.omnibox.editing {
            return None;
        }
        let prompt = |text: &str| {
            Some(Bubble {
                text: text.to_string(),
                prompt: true,
            })
        };
        if self.hints.is_some() {
            return prompt("Type a hint to follow it · Esc cancels");
        }
        if self.visual_typing() {
            return prompt("Typing into the page · Esc stops · Tab moves on");
        }
        let info = |text: &str| {
            Some(Bubble {
                text: chrome_text(text),
                prompt: false,
            })
        };
        if let Some(link) = &self.pointer.link {
            return info(link);
        }
        if let Some(url) = self.focused_url() {
            return info(url);
        }
        if self.visual_active()
            && let Some(visual) = &self.visual
            && let Some(href) = visual.state.focus.and_then(|node| visual.link_href(node))
        {
            return info(href);
        }
        if self.is_loading() {
            let target = match &self.pending_action {
                Some(BrowserAction::OpenUrl(url) | BrowserAction::NavigateActive(url)) => {
                    crate::omnibox::url_parts(url).host.to_string()
                }
                _ => String::new(),
            };
            return info(&if target.is_empty() {
                "Loading…".to_string()
            } else {
                format!("Loading {target}…")
            });
        }
        None
    }

    /// Show a notice as a toast (and in [`Self::status`]).
    pub fn notify(&mut self, text: impl Into<String>, severity: ToastSeverity) {
        self.push_toast(None, text.into(), None, severity);
    }

    /// Show a notice of the daemon about a page: its first sentence as the title, the rest below.
    pub fn notify_of_page(&mut self, text: &str) {
        let (title, body) = text.split_once(". ").unwrap_or((text, ""));
        let body = Some(chrome_text(body)).filter(|body| !body.is_empty());
        self.push_toast(None, title.to_string(), body, ToastSeverity::Info);
        self.status = text.to_string();
    }

    /// Show a notice that replaces the previous one of `slot`.
    pub fn notify_in(&mut self, slot: &'static str, text: String, severity: ToastSeverity) {
        self.push_toast(Some(slot), text, None, severity);
    }

    fn push_toast(
        &mut self,
        slot: Option<&'static str>,
        text: String,
        body: Option<String>,
        severity: ToastSeverity,
    ) {
        let title = chrome_text(&text);
        if let Some(slot) = slot {
            self.toasts.retain(|toast| toast.slot != Some(slot));
        }
        self.toasts.retain(|toast| toast.title != title);
        self.next_toast += 1;
        let duration = if severity == ToastSeverity::Error || body.is_some() {
            LONG_TOAST_DURATION
        } else {
            TOAST_DURATION
        };
        self.toasts.insert(
            0,
            Toast {
                id: format!("toast-{}", self.next_toast),
                slot,
                title,
                body,
                severity,
                expires: Some(Instant::now() + duration),
            },
        );
        self.toasts.truncate(MAX_TOASTS);
        self.toasts_changed = true;
        self.status = text;
    }

    /// Shows the page's notice as long as the page is shown, in place of another page's.
    pub(super) fn sync_page_notice(&mut self) {
        let Some(notice) = &self.page.notice else {
            self.drop_page_notice();
            return;
        };
        let title = chrome_text(&notice.title);
        let retry = self
            .keymap
            .key_label(KeyAction::Reload)
            .filter(|_| notice.retry)
            .map(|key| format!("Press {key} to try again. "));
        let body = format!(
            "{}{}",
            retry.unwrap_or_default(),
            chrome_text(&notice.detail)
        );
        self.drop_page_notice();
        self.next_toast += 1;
        let toast = Toast {
            id: format!("toast-{}", self.next_toast),
            slot: Some(PAGE_NOTICE),
            title,
            body: Some(body),
            severity: ToastSeverity::Warning,
            expires: None,
        };
        self.toasts.insert(0, toast);
        self.toasts.truncate(MAX_TOASTS);
    }

    pub(super) fn drop_page_notice(&mut self) {
        self.toasts.retain(|toast| toast.slot != Some(PAGE_NOTICE));
    }

    /// Drop expired toasts and schedule the next expiry.
    pub(super) fn expire_toasts(&mut self) -> Update<BrowserMessage> {
        let now = Instant::now();
        let before = self.toasts.len();
        self.toasts
            .retain(|toast| toast.expires.is_none_or(|expires| expires > now));
        self.toasts_changed = !self.toasts.is_empty();
        if self.toasts.len() == before {
            Update::none()
        } else {
            Update::redraw()
        }
    }

    /// Dismiss the toast at `index`.
    pub fn dismiss_toast(&mut self, index: usize) -> Update<BrowserMessage> {
        if index < self.toasts.len() {
            self.toasts.remove(index);
            return Update::redraw();
        }
        Update::none()
    }

    /// Attach the toast timer when toasts changed.
    pub(super) fn finish_update(
        &mut self,
        update: Update<BrowserMessage>,
    ) -> Update<BrowserMessage> {
        if !std::mem::take(&mut self.toasts_changed) {
            return update;
        }
        let Some(next) = self.toasts.iter().filter_map(|toast| toast.expires).min() else {
            return update;
        };
        let wait = next.saturating_duration_since(Instant::now()) + Duration::from_millis(10);
        update.with_command(Command::replace(
            CommandKey::new("browser.toasts"),
            async move {
                tokio::time::sleep(wait).await;
                Some(BrowserMessage::ToastTick)
            },
        ))
    }

    /// Stop the loading animation once nothing loads.
    pub(super) fn stop_loading_animation(
        &self,
        update: Update<BrowserMessage>,
    ) -> Update<BrowserMessage> {
        if self.is_loading() {
            update
        } else {
            update.cancel_subscription(SubscriptionKey::new("browser.loading"))
        }
    }

    /// Show a visual-mode request that may navigate as loading.
    pub(super) fn start_visual_loading(
        &mut self,
        update: Update<BrowserMessage>,
    ) -> Update<BrowserMessage> {
        if self.effect.is_none() {
            return update;
        }
        self.visual_loading = Some(Instant::now());
        update.with_subscription(loading_subscription(
            self.sync.generation,
            self.spinner.interval(),
        ))
    }

    /// Stop the page that is loading: its result is ignored.
    pub(super) fn stop_loading(&mut self) -> Update<BrowserMessage> {
        self.request_generation = self.request_generation.saturating_add(1);
        self.loading = false;
        self.visual_loading = None;
        self.pending_action = None;
        self.status.clear();
        self.notify_in("load", "Stopped loading".to_string(), ToastSeverity::Info);
        self.stop_loading_animation(
            Update::redraw().with_command(Command::cancel(CommandKey::new("browser.navigation"))),
        )
    }

    /// Switch to tab `number` (1 to 8), or the last tab (9).
    pub(super) fn select_tab(&mut self, number: u8) -> Update<BrowserMessage> {
        let index = if number >= 9 {
            self.tabs.len().checked_sub(1)
        } else {
            Some(usize::from(number.saturating_sub(1)))
        };
        self.switch_to_tab(index)
    }

    fn switch_to_tab(&mut self, index: Option<usize>) -> Update<BrowserMessage> {
        match index.and_then(|index| self.tabs.get(index)) {
            Some(tab) if !tab.active => {
                let id = tab.id.clone();
                self.action(BrowserAction::SwitchTab(id))
            }
            _ => Update::none(),
        }
    }

    fn close_tab_at(&mut self, index: usize) -> Update<BrowserMessage> {
        if self.omnibox.editing && self.omnibox.new_tab && index == self.tabs.len() {
            self.close_omnibox();
            return Update::redraw();
        }
        match self.tabs.get(index) {
            Some(tab) if tab.active => self.action(BrowserAction::CloseTab),
            Some(tab) => {
                let id = tab.id.clone();
                self.action(BrowserAction::CloseBackgroundTab(id))
            }
            None => Update::none(),
        }
    }

    // ---- omnibox -------------------------------------------------------

    /// Focus the omnibox: with the page's URL selected, or empty for a new
    /// tab.
    pub(super) fn focus_omnibox(&mut self, new_tab: bool) -> Update<BrowserMessage> {
        let url = if new_tab {
            String::new()
        } else {
            let url = self.header_title_url().1;
            if url == "about:blank" {
                String::new()
            } else {
                url.to_string()
            }
        };
        self.menu = None;
        self.hints = None;
        self.find.focused = false;
        self.omnibox = OmniboxState {
            editing: true,
            new_tab,
            input: RefCell::new(input_with(&url, true)),
            ..OmniboxState::default()
        };
        Update::redraw()
    }

    /// Leave the omnibox without navigating.
    pub fn close_omnibox(&mut self) {
        self.omnibox = OmniboxState::default();
    }

    /// Rows of the suggestion list.
    #[must_use]
    pub fn suggestion_items(&self) -> Vec<SelectableListItem> {
        let icons = self.icons;
        let palette = self.chrome_theme.palette;
        self.omnibox
            .suggestions
            .iter()
            .map(|suggestion| {
                let glyph = match suggestion.kind {
                    SuggestionKind::Typed => icons.page,
                    SuggestionKind::Search => icons.search,
                    SuggestionKind::Tab => icons.tab,
                    SuggestionKind::History => icons.history,
                };
                let line = Line::from_spans([
                    Span::styled(
                        format!(" {glyph}  "),
                        bmux_tui::style::Style::new().fg(palette.muted),
                    ),
                    Span::raw(suggestion.title.clone()),
                ]);
                let mut item = SelectableListItem::rich(suggestion.id.clone(), line);
                let detail = match suggestion.kind {
                    SuggestionKind::Tab => "Switch to tab".to_string(),
                    _ => suggestion.detail.clone(),
                };
                if !detail.is_empty() {
                    item = item.trailing(
                        Line::from_spans([Span::styled(
                            format!("{detail} "),
                            bmux_tui::style::Style::new().fg(palette.muted),
                        )]),
                        TrailingPlacement {
                            align: TrailingAlign::Right,
                            keep_visible: false,
                            gap: 3,
                        },
                    );
                }
                item
            })
            .collect()
    }

    fn refresh_suggestions(&mut self) {
        let text = self.omnibox.text();
        self.omnibox.suggestions = self.history.suggest(&text, &self.tabs, &self.search_url);
        if self.omnibox.suggestions.is_empty() {
            self.omnibox.completion.dismiss();
        } else {
            self.omnibox.completion.activate();
            let items = self.suggestion_items();
            self.omnibox.completion.reconcile(&items);
        }
    }

    pub(super) fn handle_omnibox_event(&mut self, event: &Event) -> Update<BrowserMessage> {
        if let Event::Key(stroke) = event {
            let plain = !stroke.modifiers.ctrl && !stroke.modifiers.alt;
            match stroke.key {
                KeyCode::Escape => {
                    self.close_omnibox();
                    return Update::redraw();
                }
                KeyCode::Enter => return self.submit_omnibox(),
                KeyCode::Up | KeyCode::Down | KeyCode::Tab
                    if plain && !self.omnibox.suggestions.is_empty() =>
                {
                    let command = if stroke.key == KeyCode::Up
                        || (stroke.key == KeyCode::Tab && stroke.modifiers.shift)
                    {
                        CompletionCommand::Previous
                    } else {
                        CompletionCommand::Next
                    };
                    self.move_suggestion(command);
                    return Update::redraw();
                }
                _ => {}
            }
        }
        match TextInputControl::new(&PROMPT_POLICY)
            .handle_event(self.omnibox.input.get_mut(), event)
        {
            TextInputOutcome::Submitted => self.submit_omnibox(),
            TextInputOutcome::Edited => {
                self.omnibox.chosen = false;
                self.refresh_suggestions();
                Update::redraw()
            }
            TextInputOutcome::Redraw => Update::redraw(),
            TextInputOutcome::Ignored | TextInputOutcome::EdgeUp | TextInputOutcome::EdgeDown => {
                Update::none()
            }
        }
    }

    fn move_suggestion(&mut self, command: CompletionCommand) {
        let items = self.suggestion_items();
        if !self.omnibox.chosen {
            // The first arrow press selects the first (or last) suggestion.
            self.omnibox.chosen = true;
            self.omnibox.completion.activate();
            self.omnibox.completion.reconcile(&items);
            if command == CompletionCommand::Next {
                return;
            }
        }
        let _ = CompletionInteraction::new(&items, CompletionStatus::Candidates).handle_command(
            command,
            &mut self.omnibox.completion,
            |_| false,
        );
    }

    fn submit_omnibox(&mut self) -> Update<BrowserMessage> {
        if self.omnibox.chosen
            && let Some(index) = self.omnibox.selected()
        {
            return self.accept_suggestion(index);
        }
        let text = self.omnibox.text();
        let new_tab = self.omnibox.new_tab;
        let Some(url) = resolve_input(&text, &self.search_url) else {
            return Update::redraw();
        };
        self.close_omnibox();
        self.open_target(url, new_tab)
    }

    fn open_target(&mut self, url: String, new_tab: bool) -> Update<BrowserMessage> {
        self.status.clone_from(&url);
        if new_tab || self.tabs.is_empty() {
            self.action(BrowserAction::OpenUrl(url))
        } else {
            self.action(BrowserAction::NavigateActive(url))
        }
    }

    fn accept_suggestion(&mut self, index: usize) -> Update<BrowserMessage> {
        let Some(suggestion) = self.omnibox.suggestions.get(index).cloned() else {
            return Update::none();
        };
        let new_tab = self.omnibox.new_tab;
        self.close_omnibox();
        match suggestion.action {
            SuggestionAction::Open(url) => self.open_target(url, new_tab),
            SuggestionAction::SwitchTab(id) => self.action(BrowserAction::SwitchTab(id)),
        }
    }

    // ---- find bar ------------------------------------------------------

    /// Open the find bar with the last query selected.
    pub(super) fn open_find(&mut self) -> Update<BrowserMessage> {
        self.menu = None;
        self.hints = None;
        self.close_omnibox();
        self.find.open = true;
        self.find.focused = true;
        *self.find.input.get_mut() = input_with(&self.search_query, true);
        Update::redraw()
    }

    /// The next or previous match.
    fn find_step(&mut self, reverse: bool) -> Update<BrowserMessage> {
        let action = if reverse {
            KeyAction::SearchPrevious
        } else {
            KeyAction::SearchNext
        };
        if self.visual_active()
            && let Some(update) = self.visual_key_action(action)
        {
            return update;
        }
        self.repeat_search(reverse)
    }

    pub(super) fn handle_find_event(&mut self, event: &Event) -> Update<BrowserMessage> {
        if let Event::Key(stroke) = event {
            match stroke.key {
                KeyCode::Escape => {
                    self.find.close();
                    return Update::redraw();
                }
                KeyCode::Enter => {
                    let text = self
                        .find
                        .input
                        .borrow()
                        .buffer()
                        .text()
                        .trim()
                        .to_lowercase();
                    if text != self.search_query || self.search_position.is_none() {
                        return self.run_search(&text);
                    }
                    return self.find_step(stroke.modifiers.shift);
                }
                KeyCode::Up => return self.find_step(true),
                KeyCode::Down => return self.find_step(false),
                _ => {}
            }
        }
        match TextInputControl::new(&PROMPT_POLICY).handle_event(self.find.input.get_mut(), event) {
            TextInputOutcome::Edited => {
                // Search as you type.
                let text = self.find.input.borrow().buffer().text().to_owned();
                self.run_search(&text)
            }
            TextInputOutcome::Submitted => self.find_step(false),
            TextInputOutcome::Redraw => Update::redraw(),
            TextInputOutcome::Ignored | TextInputOutcome::EdgeUp | TextInputOutcome::EdgeDown => {
                Update::none()
            }
        }
    }

    // ---- menu and modals -------------------------------------------------

    /// Open the browser menu.
    pub(super) fn open_menu(&mut self) -> Update<BrowserMessage> {
        self.close_omnibox();
        self.hints = None;
        let mut state = MenuState::new(None);
        state.set_focused(Some(0));
        self.menu = Some(Cell::new(state));
        Update::redraw()
    }

    /// Rows of the browser menu, each with the key bound to its command (from
    /// the keymap, so remapped keys show as remapped).
    #[must_use]
    pub fn menu_items(&self) -> Vec<MenuItem> {
        menu_commands()
            .into_iter()
            .map(|command| {
                let mut label = command.label().to_string();
                let marker = match command {
                    MenuCommand::Mode(mode) if mode == self.render_mode => "● ",
                    MenuCommand::Mode(_) => "○ ",
                    _ => "  ",
                };
                label.insert_str(0, marker);
                let key = command
                    .key_action()
                    .and_then(|action| self.keymap.key_label(action))
                    .map_or_else(String::new, |key| format!("{key} "));
                // The space keeps a cell of air between the key and the
                // panel's border.
                MenuItem::new(format!("{command:?}"), label).shortcut(key)
            })
            .collect()
    }

    pub(super) fn handle_menu_event(&mut self, event: &Event) -> Update<BrowserMessage> {
        let Some(popup) = self.chrome_geometry().menu else {
            self.menu = None;
            return Update::redraw();
        };
        if let Event::Mouse(mouse) = event {
            let outside = !popup.panel.contains(mouse.position);
            if outside {
                if matches!(mouse.kind, MouseEventKind::Down(_)) {
                    self.menu = None;
                    // A press on the menu button only closes the menu.
                    let on_button = self
                        .chrome_geometry()
                        .target_at(mouse.position)
                        .is_some_and(|target| target == ChromeTarget::Menu);
                    self.pointer.pressed = None;
                    if on_button {
                        return Update::redraw();
                    }
                    return Update::redraw().merge(self.handle_terminal(event));
                }
                return Update::none();
            }
        }
        let items = self.menu_items();
        let Some(cell) = &self.menu else {
            return Update::none();
        };
        let mut state = cell.get();
        let outcome = Menu::new(&items)
            .policy(MenuPolicy::context_menu())
            .handle_event(popup.rows, &mut state, event);
        cell.set(state);
        match outcome {
            MenuOutcome::Activated { index, .. } => {
                self.menu = None;
                menu_commands()
                    .get(index)
                    .map_or_else(Update::redraw, |command| self.run_menu_command(*command))
            }
            MenuOutcome::Cancelled => {
                self.menu = None;
                Update::redraw()
            }
            MenuOutcome::Redraw | MenuOutcome::Focused(_) => Update::redraw(),
            MenuOutcome::Ignored | MenuOutcome::Typeahead(_) => Update::none(),
        }
    }

    fn run_menu_command(&mut self, command: MenuCommand) -> Update<BrowserMessage> {
        match command {
            MenuCommand::NewTab => self.focus_omnibox(true),
            MenuCommand::Find => self.open_find(),
            MenuCommand::Reload => self.action(BrowserAction::Reload),
            MenuCommand::Mode(mode) => self.switch_render_mode(mode),
            MenuCommand::CloseTab => self.action(BrowserAction::CloseTab),
            MenuCommand::Console => self.toggle_console(),
            MenuCommand::Shortcuts => {
                self.overlay = Some(Overlay::Help);
                Update::redraw()
            }
            MenuCommand::About => {
                self.overlay = Some(Overlay::About);
                Update::redraw()
            }
            MenuCommand::Quit => Update::exit(),
        }
    }

    pub(super) const fn handle_overlay_event(&mut self, event: &Event) -> Update<BrowserMessage> {
        let close = match event {
            Event::Key(stroke) => matches!(
                stroke.key,
                KeyCode::Escape
                    | KeyCode::Enter
                    | KeyCode::Char('q' | '?')
                    | KeyCode::F(1)
                    | KeyCode::Space
            ),
            Event::Mouse(mouse) => matches!(mouse.kind, MouseEventKind::Up(_)),
            _ => false,
        };
        if close {
            self.overlay = None;
            self.pointer.pressed = None;
            return Update::redraw();
        }
        Update::none()
    }

    // ---- pointer ---------------------------------------------------------

    /// Pointer input over the chrome and floating panels. `None` leaves the
    /// event to the document.
    pub(super) fn handle_chrome_mouse(
        &mut self,
        mouse: MouseEvent,
    ) -> Option<Update<BrowserMessage>> {
        let geometry = self.chrome_geometry();
        let target = geometry.target_at(mouse.position);
        if let Some(update) = self.handle_toast_mouse(mouse, target.is_some()) {
            return Some(update);
        }
        // A drag that began in a focused input selects in it, wherever the
        // pointer goes; the release ends the selection.
        if let Some(input) = self.focused_line_input(self.pointer.pressed) {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    return Some(match self.line_input_mouse(input, mouse, &geometry) {
                        TextInputOutcome::Ignored => Update::none(),
                        _ => Update::redraw(),
                    });
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    self.line_input_mouse(input, mouse, &geometry);
                }
                _ => {}
            }
        }
        match mouse.kind {
            MouseEventKind::Move | MouseEventKind::Drag(_) => {
                // Over the document, its handlers track links and clear the
                // chrome hover (`set_hovered_link`).
                target?;
                let hovered = target.filter(|target| target.is_control());
                let mut changed = hovered != self.pointer.hovered;
                self.pointer.hovered = hovered;
                if let Some(ChromeTarget::Suggestion(index)) = hovered
                    && self.omnibox.selected() != Some(index)
                {
                    self.select_suggestion(index);
                    changed = true;
                }
                changed |= self.pointer.link.take().is_some();
                Some(if changed {
                    Update::redraw()
                } else {
                    Update::none()
                })
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(target) = target {
                    self.pointer.pressed = target.is_control().then_some(target);
                    if let Some(input) = self.focused_line_input(Some(target)) {
                        self.line_input_mouse(input, mouse, &geometry);
                    }
                    return Some(Update::redraw());
                }
                // A press on the page leaves the omnibox and the find input.
                let mut changed = self.omnibox.editing;
                if changed {
                    self.close_omnibox();
                }
                if self.find.focused {
                    self.find.focused = false;
                    changed = true;
                }
                if changed {
                    return Some(Update::redraw().merge(self.body_mouse(mouse)));
                }
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let pressed = self.pointer.pressed.take();
                match (pressed, target) {
                    (Some(pressed), Some(target)) if pressed == target => {
                        Some(Update::redraw().merge(self.activate_target(target)))
                    }
                    (Some(_), _) => Some(Update::redraw()),
                    (None, Some(_)) => Some(Update::none()),
                    (None, None) => None,
                }
            }
            MouseEventKind::Up(MouseButton::Middle) => match target {
                Some(ChromeTarget::Tab(index) | ChromeTarget::TabClose(index)) => {
                    Some(self.close_tab_at(index))
                }
                Some(_) => Some(Update::none()),
                None => None,
            },
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if geometry
                    .layout
                    .tabs
                    .is_some_and(|row| row.contains(mouse.position)) =>
            {
                // The wheel over the tab strip moves between tabs.
                let next = matches!(mouse.kind, MouseEventKind::ScrollDown);
                let action = if next {
                    BrowserAction::NextTab
                } else {
                    BrowserAction::PreviousTab
                };
                Some(if self.tabs.len() > 1 {
                    self.action(action)
                } else {
                    Update::none()
                })
            }
            _ => target.map(|_| Update::none()),
        }
    }

    /// Send a mouse event on to the document after the chrome reacted.
    fn body_mouse(&mut self, mouse: MouseEvent) -> Update<BrowserMessage> {
        if let Some(update) = self.handle_visual_mouse(mouse) {
            return update;
        }
        Update::none()
    }

    fn handle_toast_mouse(
        &mut self,
        mouse: MouseEvent,
        on_chrome: bool,
    ) -> Option<Update<BrowserMessage>> {
        if on_chrome || self.toasts.is_empty() {
            return None;
        }
        let rects = crate::application::toast_rects(self);
        let index = rects
            .iter()
            .position(|rect| rect.is_some_and(|rect| rect.contains(mouse.position)))?;
        Some(match mouse.kind {
            MouseEventKind::Up(MouseButton::Left) => self.dismiss_toast(index),
            _ => Update::none(),
        })
    }

    fn select_suggestion(&mut self, index: usize) {
        let items = self.suggestion_items();
        self.omnibox.chosen = true;
        self.omnibox.completion.activate();
        self.omnibox.completion.reconcile(&items);
        // Walk to the row: the completion state selects by stable id.
        for _ in 0..items.len() {
            if self.omnibox.selected() == Some(index) {
                break;
            }
            let _ = CompletionInteraction::new(&items, CompletionStatus::Candidates)
                .handle_command(
                    CompletionCommand::Next,
                    &mut self.omnibox.completion,
                    |_| false,
                );
        }
    }

    /// The focused one-row input under chrome target `target`, if any: the
    /// omnibox while editing, or the find bar's input while focused.
    fn focused_line_input(&self, target: Option<ChromeTarget>) -> Option<ChromeTarget> {
        match target? {
            ChromeTarget::Omnibox if self.omnibox.editing => Some(ChromeTarget::Omnibox),
            ChromeTarget::FindInput if self.find.focused => Some(ChromeTarget::FindInput),
            _ => None,
        }
    }

    /// Let a one-row input's text control handle a mouse press, drag or
    /// release: it places the cursor through the input's horizontal scroll,
    /// selects by word or all on repeated clicks, and scrolls while a drag
    /// passes its sides.
    fn line_input_mouse(
        &mut self,
        target: ChromeTarget,
        mouse: MouseEvent,
        geometry: &ChromeGeometry,
    ) -> TextInputOutcome {
        let (rect, state) = match target {
            ChromeTarget::Omnibox => match geometry.toolbar {
                Some(toolbar) => (toolbar.omnibox_text, self.omnibox.input.get_mut()),
                None => return TextInputOutcome::Ignored,
            },
            ChromeTarget::FindInput => match &geometry.find {
                Some(find) => (find.input, self.find.input.get_mut()),
                None => return TextInputOutcome::Ignored,
            },
            _ => return TextInputOutcome::Ignored,
        };
        // Painting measures the input in its own coordinates; route the
        // pointer in the terminal's, where the input sits at `rect`.
        state.set_single_line(true);
        state.set_content_area(rect, &PROMPT_POLICY);
        TextInputControl::new(&PROMPT_POLICY).handle_event(state, &Event::Mouse(mouse))
    }

    /// Activate a chrome control (a left click released on it).
    fn activate_target(&mut self, target: ChromeTarget) -> Update<BrowserMessage> {
        if !matches!(
            target,
            ChromeTarget::Omnibox | ChromeTarget::Suggestion(_) | ChromeTarget::Background
        ) && self.omnibox.editing
        {
            let ghost = self.omnibox.new_tab && target == ChromeTarget::Tab(self.tabs.len());
            if !ghost {
                self.close_omnibox();
            }
        }
        match target {
            ChromeTarget::Tab(index) => self.switch_to_tab(Some(index)),
            ChromeTarget::TabClose(index) => self.close_tab_at(index),
            ChromeTarget::MoreLeft => self.action(BrowserAction::PreviousTab),
            ChromeTarget::MoreRight => self.action(BrowserAction::NextTab),
            ChromeTarget::NewTab => self.focus_omnibox(true),
            ChromeTarget::Back if self.can_go_back() => self.action(BrowserAction::Back),
            ChromeTarget::Forward if self.can_go_forward() => self.action(BrowserAction::Forward),
            ChromeTarget::Reload if self.is_loading() => self.stop_loading(),
            ChromeTarget::Reload => self.action(BrowserAction::Reload),
            ChromeTarget::Omnibox if !self.omnibox.editing => self.focus_omnibox(false),
            ChromeTarget::Mode(mode) => self.switch_render_mode(mode),
            ChromeTarget::ModeCycle => self.cycle_render_mode(),
            ChromeTarget::Menu => self.open_menu(),
            ChromeTarget::Suggestion(index) => self.accept_suggestion(index),
            ChromeTarget::FindInput => {
                self.find.focused = true;
                Update::redraw()
            }
            ChromeTarget::FindPrevious => self.find_step(true),
            ChromeTarget::FindNext => self.find_step(false),
            ChromeTarget::FindClose => {
                self.find.close();
                Update::redraw()
            }
            ChromeTarget::Back
            | ChromeTarget::Forward
            | ChromeTarget::Omnibox
            | ChromeTarget::MenuItem(_)
            | ChromeTarget::Engine
            | ChromeTarget::Background => Update::none(),
        }
    }

    /// The pointer moved over the document at `point` (reader and page
    /// modes): track the link under it for the status bubble.
    pub(super) fn hover_link(&mut self, point: Point) -> Update<BrowserMessage> {
        let link = self
            .target_regions
            .iter()
            .rev()
            .find(|(_, area)| area.contains(point))
            .and_then(|(focus, _)| match focus {
                Focus::Link(id) => self.document.link(*id).map(|link| link.url.clone()),
                _ => None,
            });
        self.set_hovered_link(link)
    }

    /// Remember the link under the pointer; redraw when it changed.
    pub(super) fn set_hovered_link(&mut self, link: Option<String>) -> Update<BrowserMessage> {
        let hovered = self.pointer.hovered.take().is_some();
        if self.pointer.link == link && !hovered {
            return Update::none();
        }
        self.pointer.link = link;
        Update::redraw()
    }

    /// The title of tab `index` (the new-tab placeholder past the end), cut
    /// and padded to `width` cells.
    #[must_use]
    pub fn tab_title(&self, index: usize, width: usize) -> String {
        let label = self.tabs.get(index).map_or_else(
            || "New tab".to_string(),
            |tab| {
                if tab.active {
                    let (title, url) = self.header_title_url();
                    crate::omnibox::tab_label(title, url)
                } else {
                    crate::omnibox::tab_label(&tab.title, &tab.url)
                }
            },
        );
        fit(&label, width)
    }
}

/// `text` cut to `width` cells with an ellipsis, padded to exactly `width`.
#[must_use]
pub fn fit(text: &str, width: usize) -> String {
    let mut out = truncate_to_display_width(text, width);
    let pad = width.saturating_sub(display_width(&out));
    out.extend(std::iter::repeat_n(' ', pad));
    out
}
