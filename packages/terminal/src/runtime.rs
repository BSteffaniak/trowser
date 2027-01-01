//! Trowser-owned interactive state machine for the BMUX TUI runtime.
//!
//! The document body is a BMUX `VirtualListComponent` over the page's
//! [`Document`] items. Its position is a keyed anchor, so it survives
//! reflow, resizes and the background re-extractions of scroll syncs.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_html_models::{InputEvent, NodeId};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_text_edit::TextEditBuffer;
use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx, LayoutNode};
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::hit::HitMap;
use bmux_tui::interaction::InteractionRouter;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui_components::action_row::{
    ActionButton, ActionRow, ActionRowOutcome, ActionRowPolicy, ActionRowState,
};
use bmux_tui_components::spinner::Spinner;
use bmux_tui_components::text_input::{
    EdgePolicy, KeyboardPolicy, TextInputControl, TextInputOutcome, TextInputPolicy,
    TextInputState, ViewportPolicy,
};
use bmux_tui_components::toast_stack::ToastSeverity;
use bmux_tui_components::virtual_list::{
    AnchorOffset, Edge, ListAnchor, ListPosition, NoSourceMap, PageStep, ScrollInputSource,
    ScrollbarMark, ScrollbarMarkPosition, StickyHeaders, VirtualListAction, VirtualListChrome,
    VirtualListComponent, VirtualListState,
};
use bmux_tui_runtime::{
    Command, Invalidation, Program, RuntimeEvent, Subscription, SubscriptionKey, Update,
};
use trowser_render::{BlockId, BlockKind, ControlKind, SemanticPage};
use trowser_session_models::ActionId;

use crate::RenderMode;
use crate::document::{Document, ItemKey, ItemKind};
use crate::icons::Icons;
use crate::items::{DocumentSource, Focus, ItemContext};
use crate::keymap::{KeyAction, Keymap};
use crate::layout::BrowserLayout;
use crate::omnibox::History;
use crate::theme::{ChromeTheme, DocumentTheme};
use crate::visual::{
    RasterWant, VisualBase, VisualLoaded, VisualPage, VisualRequest, VisualSync, content_area,
    dom_key,
};

mod console;
mod ui;

pub use console::{ConsolePanel, ConsoleRow, console_rows_area};
pub use ui::{
    Bubble, FindState, MenuCommand, OmniboxState, Overlay, PointerState, Toast, UiOptions, fit,
    menu_commands,
};

/// Hit-id prefix of the close-all confirmation dialog's buttons.
pub const CONFIRM_DIALOG_ID: &str = "chrome.confirm";
const CONFIRM_ACTIONS_PREFIX: &str = "chrome.confirm.actions.";
const CONFIRM_CANCEL: &str = "cancel";
const CONFIRM_CLOSE_ALL: &str = "close-all";

/// Buttons of the close-all confirmation dialog, in display order.
#[must_use]
pub fn confirm_close_all_actions() -> [ActionButton; 2] {
    [
        ActionButton::new(CONFIRM_CANCEL, "Cancel"),
        ActionButton::new(CONFIRM_CLOSE_ALL, "Close all"),
    ]
}

/// Single-row prompt editing: Enter submits; cursor movement, word editing,
/// paste, selection and undo use BMUX's standard readline keymap.
pub const PROMPT_POLICY: TextInputPolicy = TextInputPolicy {
    keyboard: KeyboardPolicy {
        shift_enter: None,
        ..KeyboardPolicy::chat_composer()
    },
    viewport: ViewportPolicy {
        auto_scroll_to_cursor: true,
        min_rows: 1,
        max_rows: Some(1),
    },
    edge: EdgePolicy::disabled(),
    ..TextInputPolicy::chat_composer()
};

/// Idle time after local scrolling before the browser scroll position is synced.
pub const SCROLL_SYNC_DELAY: Duration = Duration::from_millis(250);

/// Page distance the local view must move before the browser is synced.
const SCROLL_SYNC_THRESHOLD_PX: u32 = 200;

/// Approximate CSS pixels per terminal row, for positions inside a block.
const PX_PER_ROW: u32 = 18;

/// Hint label alphabet, home row first.
const HINT_KEYS: &str = "asdfghjklqwertyuiopzxcvbnm";

/// CLI-owned asynchronous effect factory used by the terminal state machine.
///
/// [`BrowserAction::ScrollTo`] is a background sync: the effect should wait
/// [`SCROLL_SYNC_DELAY`] under its own replaceable command key and answer with
/// [`BrowserMessage::ScrollSynced`] rather than [`BrowserMessage::PageLoaded`].
pub type BrowserEffect =
    std::sync::Arc<dyn Fn(BrowserAction, u64, ClientView) -> Command<BrowserMessage> + Send + Sync>;

/// What the client shows while an effect runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientView {
    /// The terminal.
    pub size: Size,
    /// The document row at the top of a page in visual mode: where the page is when it is left.
    pub scroll_row: Option<u32>,
}

/// Application messages produced by asynchronous browser/daemon commands.
#[derive(Debug, Clone)]
pub enum BrowserMessage {
    /// Begin one browser action after the runtime starts admitting terminal input.
    StartAction(BrowserAction),
    /// A page is ready after navigation or an action.
    PageLoaded {
        /// Sanitized browser page.
        page: Box<SemanticPage>,
        /// Current daemon-owned tab summaries after the operation.
        tabs: Vec<trowser_session_models::TabSummary>,
        /// Monotonic request generation used to reject stale completions.
        generation: u64,
    },
    /// A debounced background scroll sync refreshed the page after local scrolling.
    ScrollSynced {
        /// Sanitized browser page at the synced scroll position.
        page: Box<SemanticPage>,
        /// Request generation current when the sync was issued.
        generation: u64,
    },
    /// The page that is shown did what it had put off until after its load, or some of it.
    PageSettled {
        /// Sanitized browser page as it is now.
        page: Box<SemanticPage>,
        /// Current daemon-owned tab summaries.
        tabs: Vec<trowser_session_models::TabSummary>,
        /// Request generation that loaded the page.
        generation: u64,
        /// Whether it has settled: it is not read again.
        done: bool,
    },
    /// Advance the loading indicator through normal runtime invalidation.
    LoadingTick {
        /// Request generation whose loading state should advance.
        generation: u64,
    },
    /// A visual-mode frame arrived (already applied to its base).
    VisualLoaded {
        /// The frame and what the request did.
        loaded: Box<VisualLoaded>,
        /// Visual request generation, to reject stale completions.
        generation: u64,
    },
    /// Time to ask for the next frame of a visual page whose timers run.
    VisualTick {
        /// Visual request generation when it was scheduled; a newer request
        /// makes it stale.
        generation: u64,
    },
    /// A visual-mode request failed (for example on a CDP tab).
    VisualFailed {
        /// Human-readable failure text.
        message: String,
        /// Visual request generation, to reject stale completions.
        generation: u64,
    },
    /// Daemon tab summaries changed without the active page changing (a
    /// background tab was closed).
    TabsUpdated {
        /// Current daemon-owned tab summaries.
        tabs: Vec<trowser_session_models::TabSummary>,
        /// Request generation, to reject stale completions.
        generation: u64,
    },
    /// Time to drop expired toasts.
    ToastTick,
    /// The active tab laid out for print, for print preview.
    PrintPreview {
        /// Its pages, painted to cells.
        pages: Vec<bmux_html_models::LayoutSnapshot>,
        /// Request generation, to reject stale completions.
        generation: u64,
    },
    /// What the pages of a tab logged since the last time, for the console panel.
    ConsoleRead {
        /// The tab.
        tab: trowser_session_models::TabId,
        /// Its new entries, or why there are none.
        result: Result<trowser_browser::ConsolePart, String>,
    },
    /// A browser command failed.
    Failed {
        /// Human-readable failure text.
        message: String,
        /// Monotonic request generation used to reject stale completions.
        generation: u64,
    },
}

/// Product actions requested by terminal input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserAction {
    /// Load the daemon's active tab snapshot during application startup.
    LoadActiveSnapshot,
    /// Open a URL in a new tab.
    OpenUrl(String),
    /// Navigate the active tab to a URL (a new tab when none is active).
    NavigateActive(String),
    /// Navigate backward.
    Back,
    /// Navigate forward.
    Forward,
    /// Reload the active page.
    Reload,
    /// Activate a browser element by its action id (details, media).
    ActivateAction(ActionId),
    /// Follow a numbered link.
    FollowLink {
        /// One-based link number.
        link_id: u32,
        /// Stable browser action id when available.
        action_id: Option<ActionId>,
    },
    /// Activate a numbered form control.
    ClickControl {
        /// One-based control number.
        control_id: u32,
        /// Stable browser action id when available.
        action_id: Option<ActionId>,
    },
    /// Input text into a numbered form control.
    InputControl {
        /// One-based control number.
        control_id: u32,
        /// Stable browser action id when available.
        action_id: Option<ActionId>,
        /// Submitted text.
        text: String,
    },
    /// Sync the browser to an absolute scroll offset after local scrolling.
    ScrollTo(u32),
    /// Switch to a daemon-owned browser tab.
    SwitchTab(trowser_session_models::TabId),
    /// Switch to the next daemon-owned browser tab.
    NextTab,
    /// Switch to the previous daemon-owned browser tab.
    PreviousTab,
    /// Close the active daemon-owned browser tab.
    CloseTab,
    /// Close a daemon-owned browser tab that is not the active one; answered
    /// with [`BrowserMessage::TabsUpdated`].
    CloseBackgroundTab(trowser_session_models::TabId),
    /// Close every daemon-owned browser tab.
    CloseAllTabs,
    /// Let the page of a tab, which is shown already, do what it put off until after its load;
    /// answered with [`BrowserMessage::PageSettled`] once it has.
    Settle(trowser_session_models::TabId),
    /// Read the page of a tab again in a moment, as it settles; answered with
    /// [`BrowserMessage::PageSettled`].
    LookAgain(trowser_session_models::TabId),
    /// Lay the active native tab out for print on pages `cols` cells wide; answered with
    /// [`BrowserMessage::PrintPreview`].
    PrintPreview {
        /// Body width in cells.
        cols: u16,
    },
    /// Read what the pages of a tab logged, under a replaceable command key of its own; answered
    /// with [`BrowserMessage::ConsoleRead`].
    Console {
        /// The tab.
        tab: trowser_session_models::TabId,
        /// What the client has.
        after: Option<trowser_browser::ConsoleCursor>,
        /// Whether to forget the entries first.
        clear: bool,
        /// How long to wait before.
        delay: Duration,
    },
    /// Put text on the terminal's clipboard. Not answered.
    Copy(String),
    /// Visual page mode: wait until the daemon says that the frame shown is worth following by
    /// another; answered with [`BrowserMessage::VisualTick`].
    VisualWait {
        /// The tab shown.
        tab: trowser_session_models::TabId,
        /// Its frame.
        frame: u64,
        /// When to ask for the next one if the daemon cannot say.
        wake: Duration,
    },
    /// Visual page mode: lay the active native tab out on `cols` x `rows`
    /// cells (after dispatching any input) and return its frame, as a delta of
    /// `base` when the daemon still has it.
    Visual {
        /// What to do.
        request: VisualRequest,
        /// Body width in cells.
        cols: u16,
        /// Body height in cells.
        rows: u16,
        /// The frame the client holds.
        base: Option<VisualBase>,
        /// The search query whose matches the frame should carry.
        find: Option<String>,
        /// The islands whose pixels the frame should carry (clients that can
        /// show images).
        images: Option<RasterWant>,
        /// The document row the view starts at (the daemon lists the root
        /// content around it).
        scroll_row: Option<u32>,
    },
}

/// Prompt currently owned by the interactive trowser UI.
///
/// Editable text lives in [`BrowserProgram::prompt_input`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptState {
    /// Text entry for one form control.
    ControlInput {
        /// Control number.
        control_id: u32,
        /// Stable browser action id when available.
        action_id: Option<ActionId>,
    },
    /// Confirmation before closing every browser tab.
    ConfirmCloseAll,
}

impl PromptState {
    /// Return the prompt label shown in application chrome.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::ControlInput { .. } => "Text: ",
            Self::ConfirmCloseAll => "Close all tabs? [y/N] ",
        }
    }

    /// Whether this prompt collects editable text.
    #[must_use]
    pub const fn is_editable(&self) -> bool {
        !matches!(self, Self::ConfirmCloseAll)
    }
}

/// What a link hint activates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintTarget {
    /// A link or control of the reader or page view.
    Page(Focus),
    /// A link or focus target of the visual page (a document node).
    Visual(NodeId),
}

/// One labelled target of link-hint mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    /// Keys that select the target.
    pub label: String,
    /// The target.
    pub target: HintTarget,
    /// Where its label is drawn, in terminal cells.
    pub at: Point,
}

/// Link-hint mode: visible targets labelled for activation by typing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HintState {
    /// Labelled targets.
    pub hints: Vec<Hint>,
    /// Keys typed so far.
    pub typed: String,
}

/// Interactive trowser state owned above BMUX's generic runtime.
pub struct BrowserProgram {
    /// Current sanitized browser page.
    pub page: SemanticPage,
    document: Document,
    /// Changes whenever items may lay out differently.
    revision: u64,
    /// Active render mode.
    pub render_mode: RenderMode,
    /// The mode the user wants: the configured default until `m` changes it.
    /// A tab that can't be shown visually falls back to reader mode for that
    /// page only; the next page returns to this mode.
    preferred_mode: RenderMode,
    /// Title and URL of the document the latest visual frame showed (the
    /// semantic page lags behind navigations made in visual mode).
    visual_header: Option<(String, String)>,
    /// Chrome runs expanded in page mode, keyed by their first block.
    expanded: BTreeSet<BlockId>,
    list: RefCell<VirtualListState<ItemKey>>,
    /// Body rectangle and list layout of the last painted frame.
    body: RefCell<Option<(Rect, LayoutNode)>>,
    /// Focused link or control.
    pub focus: Option<Focus>,
    /// Link-hint mode, when active.
    pub hints: Option<HintState>,
    /// Activatable targets of the last committed frame, top to bottom.
    visible_targets: Vec<(Focus, Point)>,
    /// Every committed target region (a wrapped link has one per row).
    target_regions: Vec<(Focus, Rect)>,
    theme: DocumentTheme,
    /// Whether terminal graphics can show image previews.
    pub graphics: bool,
    /// Current status text.
    pub status: String,
    /// Current in-document search query.
    pub search_query: String,
    /// The selected search match and the match count, once a search ran.
    pub search_position: Option<(Option<usize>, usize)>,
    search_marks: Vec<ScrollbarMark<ItemKey>>,
    /// Current daemon tab summaries.
    pub tabs: Vec<trowser_session_models::TabSummary>,
    /// Prompt state, when the application is collecting local input.
    pub prompt: Option<PromptState>,
    /// Editable prompt text, cursor, selection and undo history.
    ///
    /// Shared with the prompt component during painting, hence the `RefCell`.
    pub prompt_input: RefCell<TextInputState>,
    /// Whether an asynchronous browser operation is pending.
    pub loading: bool,
    /// When the pending browser operation started, for the loading spinner.
    pub loading_started: Instant,
    /// Loading indicator animation.
    pub spinner: Spinner,
    /// A visual-mode request that may navigate (a link click) is in flight
    /// since this instant: the chrome shows it as loading.
    pub visual_loading: Option<Instant>,
    /// Focus state of the close-all confirmation dialog buttons.
    pub confirm_actions: Cell<ActionRowState>,
    keymap: Keymap,
    interaction_router: InteractionRouter,
    /// Chrome colors.
    pub chrome_theme: ChromeTheme,
    /// Chrome glyphs.
    pub icons: Icons,
    /// Search URL for omnibox text that is not an address.
    pub search_url: String,
    /// Pages visited this session, for omnibox suggestions.
    pub history: History,
    /// The omnibox.
    pub omnibox: OmniboxState,
    /// The find bar.
    pub find: FindState,
    /// What the pointer is over and pressing.
    pub pointer: PointerState,
    /// The open browser menu.
    pub menu: Option<Cell<bmux_tui_components::menu::MenuState>>,
    /// The open modal panel.
    pub overlay: Option<Overlay>,
    /// The console panel, while it is open.
    pub console: Option<ConsolePanel>,
    /// Transient notices, newest first.
    pub toasts: Vec<Toast>,
    next_toast: u64,
    toasts_changed: bool,
    /// Rows of the about panel: label and value.
    pub about: Vec<(String, String)>,
    /// Last known terminal size.
    pub terminal_size: Size,
    /// Product action awaiting execution by the CLI integration layer.
    pub pending_action: Option<BrowserAction>,
    effect: Option<BrowserEffect>,
    request_generation: u64,
    /// The request that loaded the page, while the page settles in the background.
    settling: Option<u64>,
    /// What the page has become, held back while link hints label the one that is shown.
    settled_page: Option<Box<SemanticPage>>,
    /// Page offset the browser was last synced to.
    synced_y: u32,
    /// The visual page, once the daemon sent one.
    pub visual: Option<VisualPage>,
    /// The print preview shown over the page (pages laid out on paper), while open.
    pub preview: Option<VisualPage>,
    sync: VisualSync,
}

impl BrowserProgram {
    /// Create interactive state for one page.
    #[must_use]
    pub fn new(page: SemanticPage, terminal_size: Size) -> Self {
        let keymap = Keymap::defaults();
        let render_mode = RenderMode::default();
        let expanded = BTreeSet::new();
        let document = Document::new(&page, render_mode, &expanded);
        let synced_y = page.scroll_y_px;
        let mut program = Self {
            page,
            document,
            revision: 1,
            render_mode,
            expanded,
            list: RefCell::new(new_list_state()),
            body: RefCell::new(None),
            focus: None,
            hints: None,
            visible_targets: Vec::new(),
            target_regions: Vec::new(),
            theme: DocumentTheme::terminal(),
            graphics: false,
            status: String::new(),
            search_query: String::new(),
            search_position: None,
            search_marks: Vec::new(),
            tabs: Vec::new(),
            prompt: None,
            prompt_input: RefCell::new(TextInputState::default()),
            loading: false,
            loading_started: Instant::now(),
            spinner: Spinner::braille(),
            visual_loading: None,
            confirm_actions: Cell::new(ActionRowState::default()),
            keymap,
            interaction_router: InteractionRouter::new(),
            chrome_theme: ChromeTheme::default(),
            icons: Icons::default(),
            search_url: ui::DEFAULT_SEARCH_URL.to_string(),
            history: History::default(),
            omnibox: OmniboxState::default(),
            find: FindState::default(),
            pointer: PointerState::default(),
            menu: None,
            overlay: None,
            console: None,
            toasts: Vec::new(),
            next_toast: 0,
            toasts_changed: false,
            about: Vec::new(),
            terminal_size,
            pending_action: None,
            effect: None,
            request_generation: 0,
            settling: None,
            settled_page: None,
            synced_y,
            visual: None,
            preview: None,
            sync: VisualSync::default(),
            preferred_mode: render_mode,
            visual_header: None,
        };
        program.restore_page_position();
        program
    }

    /// The page's items in the current mode.
    #[must_use]
    pub const fn document(&self) -> &Document {
        &self.document
    }

    /// Install key bindings (for example built from config overrides).
    pub fn set_keymap(&mut self, keymap: Keymap) {
        self.keymap = keymap;
    }

    /// The key bindings.
    #[must_use]
    pub const fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    /// Frame rows for the current terminal size. The chrome always takes the
    /// same rows (transient UI floats over the body), so the renderer and
    /// every input and scroll calculation agree on where the body is.
    #[must_use]
    pub const fn layout(&self) -> BrowserLayout {
        BrowserLayout::for_size(self.terminal_size)
    }

    /// Set the render mode pages open in (the configured default).
    pub fn set_render_mode_preference(&mut self, mode: RenderMode) {
        self.preferred_mode = mode;
        if self.render_mode != mode {
            self.render_mode = mode;
            self.rebuild_document();
        }
    }

    /// The title and URL the header shows: the visual frame's while in visual
    /// mode, else the semantic page's.
    #[must_use]
    pub fn header_title_url(&self) -> (&str, &str) {
        if self.render_mode == RenderMode::Visual
            && let Some((title, url)) = &self.visual_header
        {
            return (title, url);
        }
        (&self.page.title, &self.page.url)
    }

    /// Install the CLI-owned browser/daemon effect factory.
    pub fn set_effect(&mut self, effect: BrowserEffect) {
        self.effect = Some(effect);
    }

    /// Replace daemon tab state.
    pub fn set_tabs(&mut self, tabs: Vec<trowser_session_models::TabSummary>) {
        self.tabs = tabs;
    }

    /// Start a replaceable browser request and return its generation.
    pub fn begin_request(&mut self, status: impl Into<String>) -> u64 {
        self.request_generation = self.request_generation.saturating_add(1);
        self.status = status.into();
        self.loading = true;
        self.loading_started = Instant::now();
        self.request_generation
    }

    /// Commit the exact interaction scene from one successful presentation.
    pub fn commit_interactions(&mut self, scene: HitMap) {
        self.target_regions = scene
            .regions()
            .iter()
            .filter_map(|region| Some((Focus::from_hit_id(region.id.as_str())?, region.area)))
            .collect();
        let mut seen = BTreeSet::new();
        let mut targets = scene
            .regions()
            .iter()
            .filter_map(|region| {
                let focus = Focus::from_hit_id(region.id.as_str())?;
                let at = Point::new(region.area.x, region.area.y);
                (seen.insert(focus) && region.area.width > 0).then_some((focus, at))
            })
            .collect::<Vec<_>>();
        targets.sort_by_key(|(_, at)| (at.y, at.x));
        self.visible_targets = targets;
        self.interaction_router.commit_scene(scene, None);
    }

    /// Current prompt text, empty when no prompt is open.
    #[must_use]
    pub fn prompt_text(&self) -> String {
        self.prompt_input.borrow().buffer().text().to_owned()
    }

    /// The URL of the focused link, for the status line.
    #[must_use]
    pub fn focused_url(&self) -> Option<&str> {
        match self.focus? {
            Focus::Link(id) => self.document.link(id).map(|link| link.url.as_str()),
            _ => None,
        }
    }

    /// The visual page, when the body shows it.
    #[must_use]
    pub fn shown_visual_page(&self) -> Option<&VisualPage> {
        self.preview.as_ref().or_else(|| {
            self.visual
                .as_ref()
                .filter(|_| self.render_mode == RenderMode::Visual)
        })
    }

    /// Paint the document into `body`, remembering the layout for input routing.
    pub fn paint_document(&self, cx: &mut PaintCx<'_, '_>, body: Rect) {
        if body.is_empty() {
            return;
        }
        if let Some(preview) = &self.preview {
            preview.paint(cx, body, &self.theme);
            return;
        }
        if self.render_mode == RenderMode::Visual
            && let Some(visual) = &self.visual
        {
            visual.paint(cx, body, &self.theme);
            return;
        }
        let source = self.source();
        let list = self.list_component(&source);
        let layout = list.layout(
            Constraints::tight(Size::new(body.width, body.height)),
            &mut LayoutCx::new(),
        );
        cx.with_child(
            i32::from(body.x),
            i64::from(body.y),
            LocalRect::new(0, 0, body.width, body.height),
            |cx| list.paint(&layout, cx),
        );
        drop(list);
        *self.body.borrow_mut() = Some((body, layout));
    }

    fn source(&self) -> DocumentSource<'_> {
        DocumentSource {
            page: &self.page,
            document: &self.document,
            cx: ItemContext {
                theme: &self.theme,
                focus: self.focus,
                search: (!self.search_query.is_empty()).then_some(self.search_query.as_str()),
                graphics: self.graphics,
                revision: self.revision,
                number_links: false,
            },
        }
    }

    fn list_component<'a>(
        &'a self,
        source: &'a DocumentSource<'a>,
    ) -> VirtualListComponent<'a, ItemKey, DocumentSource<'a>> {
        VirtualListComponent::new("document", source, &self.list)
            .chrome(
                VirtualListChrome::interactive()
                    .keyboard(false)
                    .wheel_rows(3),
            )
            .scrollbar_marks(&self.search_marks)
    }

    fn viewport_height(&self) -> u64 {
        u64::from(self.layout().body.height.max(1))
    }

    /// Rebuild the items after the page, mode or expansion changed.
    fn rebuild_document(&mut self) {
        let old_keys = self
            .document
            .items()
            .iter()
            .map(|item| item.key)
            .collect::<Vec<_>>();
        self.document = Document::new(&self.page, self.render_mode, &self.expanded);
        self.revision = self.revision.wrapping_add(1);
        let new_keys = self
            .document
            .items()
            .iter()
            .map(|item| item.key)
            .collect::<Vec<_>>();
        // Report only the changed middle: keys kept in place keep their
        // measured rows, so the keyed position resolves without a jump.
        let prefix = old_keys
            .iter()
            .zip(&new_keys)
            .take_while(|(old, new)| old == new)
            .count();
        let suffix = old_keys[prefix..]
            .iter()
            .rev()
            .zip(new_keys[prefix..].iter().rev())
            .take_while(|(old, new)| old == new)
            .count();
        let list = self.list.get_mut();
        if prefix + suffix < old_keys.len().max(new_keys.len()) {
            list.note_splice(
                prefix..old_keys.len() - suffix,
                new_keys.len() - prefix - suffix,
            );
        }
        list.invalidate_all();
        if let Some(focus) = self.focus
            && !self.focus_exists(focus)
        {
            self.focus = None;
        }
        self.refresh_search_marks();
    }

    /// Show a freshly loaded page from its top, or from the browser's scroll
    /// position when it restored one (back/forward).
    fn show_new_page(&mut self, page: SemanticPage) {
        self.page = page;
        self.expanded.clear();
        self.focus = None;
        self.hints = None;
        self.settling = None;
        self.settled_page = None;
        self.document = Document::new(&self.page, self.render_mode, &self.expanded);
        self.revision = self.revision.wrapping_add(1);
        *self.list.get_mut() = new_list_state();
        self.synced_y = self.page.scroll_y_px;
        self.restore_page_position();
        self.refresh_search_marks();
    }

    /// Show what the current page has become. The view, the focus and what is being typed stay
    /// where they are: block ids are stable across extractions, but the numbers of links and
    /// controls are not.
    fn show_page_again(&mut self, page: SemanticPage) {
        let focused = self.focus.map(|focus| (focus, self.focus_action(focus)));
        self.page = page;
        if self.page.notice.is_none() {
            self.drop_page_notice();
        }
        self.rebuild_document();
        if let Some((focus, Some(action))) = focused {
            let same = (self.focus_targets().into_iter())
                .map(|(_, target)| target)
                .find(|target| self.focus_action(*target).as_ref() == Some(&action));
            self.focus = same.or_else(|| {
                // (An element without a stable id of its own.)
                (self.focus_action(focus).is_none() && self.focus_exists(focus)).then_some(focus)
            });
        }
    }

    /// The stable id of what `focus` numbers.
    fn focus_action(&self, focus: Focus) -> Option<ActionId> {
        match focus {
            Focus::Link(id) => self.document.link(id)?.action_id.clone(),
            Focus::Control(id) => self.document.control_by_id(id)?.action_id.clone(),
            Focus::Disclosure(_) | Focus::Media(_) | Focus::Region(_) => None,
        }
    }

    /// Lets the page of the active tab settle while it is shown. (In visual mode a native page
    /// is shown by the frames it is asked for.)
    fn settle_in_background(&mut self, update: Update<BrowserMessage>) -> Update<BrowserMessage> {
        let tab = self.tabs.iter().find(|tab| tab.active);
        let Some(tab) = tab.filter(|tab| {
            let is_visual = self.render_mode == RenderMode::Visual
                && tab.backend == Some(trowser_session_models::TabBackend::Native);
            tab.backend.is_some() && !is_visual && !self.page.failed
        }) else {
            return update;
        };
        let Some(effect) = self.effect.as_ref() else {
            return update;
        };
        let generation = self.request_generation;
        self.settling = Some(generation);
        let view = self.client_view();
        update
            .with_command(effect(
                BrowserAction::Settle(tab.id.clone()),
                generation,
                view,
            ))
            .with_command(effect(
                BrowserAction::LookAgain(tab.id.clone()),
                generation,
                view,
            ))
    }

    /// The page that is shown has settled (`done`), or is about to.
    fn page_settled(
        &mut self,
        page: Box<SemanticPage>,
        tabs: Vec<trowser_session_models::TabSummary>,
        done: bool,
    ) -> Update<BrowserMessage> {
        let update = if tabs == self.tabs {
            Update::none()
        } else {
            Update::redraw()
        };
        self.set_tabs(tabs);
        self.settled_page = Some(page);
        if done {
            self.settling = None;
        } else if let (Some(effect), Some(generation), Some(tab)) = (
            self.effect.as_ref(),
            self.settling,
            self.tabs.iter().find(|tab| tab.active),
        ) {
            let again = BrowserAction::LookAgain(tab.id.clone());
            return update.with_command(effect(again, generation, self.client_view()));
        }
        update
    }

    /// Shows what the page has become, unless something that must stay in place is on screen.
    fn show_settled_page(&mut self) -> bool {
        if self.hints.is_some() || self.loading {
            return false;
        }
        let Some(page) = self.settled_page.take() else {
            return false;
        };
        if *page == self.page {
            return false;
        }
        // A script may have gone to another page: nothing of the old one is left to stay at.
        let other = page.url != self.page.url && {
            let blocks: BTreeMap<_, _> = (self.page.blocks.iter())
                .map(|block| (block.id, &block.kind))
                .collect();
            !(page.blocks.iter()).any(|block| blocks.get(&block.id) == Some(&&block.kind))
        };
        if page.url != self.page.url {
            self.history.record(&page.url, &page.title);
        }
        if other {
            let settling = self.settling;
            self.show_new_page(*page);
            self.settling = settling;
        } else {
            self.show_page_again(*page);
        }
        true
    }

    fn restore_page_position(&mut self) {
        let y = self.page.scroll_y_px;
        if y == 0 {
            return;
        }
        let key = self.document.items().iter().find_map(|item| {
            let ItemKind::Block(index) = item.kind else {
                return None;
            };
            let layout = self.page.blocks[index].layout?;
            (layout.y + layout.height >= f64::from(y)).then_some(item.key)
        });
        if let Some(key) = key {
            let position = self.anchor_at(key);
            self.list.get_mut().set_position(position);
        }
    }

    /// Page offset in CSS pixels of the top of the view.
    fn top_page_y(&self) -> u32 {
        let list = self.list.borrow();
        let (key, rows) = match list.position() {
            ListPosition::Top => return 0,
            ListPosition::FollowBottom => match self.document.items().last() {
                Some(item) => (item.key, 0),
                None => return 0,
            },
            ListPosition::Anchored(anchor) | ListPosition::Overscrolled(anchor) => {
                let rows = match anchor.offset {
                    AnchorOffset::Row(rows) => rows,
                    AnchorOffset::Source { row_delta, .. } => row_delta,
                };
                (anchor.key, rows)
            }
        };
        let block_y = self.item_page_y(key).unwrap_or(0);
        block_y.saturating_add(
            u32::try_from(rows)
                .unwrap_or(u32::MAX)
                .saturating_mul(PX_PER_ROW),
        )
    }

    fn item_page_y(&self, key: ItemKey) -> Option<u32> {
        let index = self.document.index_of(key)?;
        let blocks = match &self.document.items()[index].kind {
            ItemKind::Block(block) => *block..*block + 1,
            ItemKind::Region { blocks, .. } => blocks.clone(),
        };
        self.page.blocks[blocks]
            .iter()
            .find_map(|block| block.layout)
            .map(|layout| page_px(layout.y))
    }

    fn open_prompt(&mut self, prompt: PromptState, initial: &str) -> Update<BrowserMessage> {
        self.prompt = Some(prompt);
        self.hints = None;
        let mut input = TextInputState::new(TextEditBuffer::from_text(initial));
        input.set_single_line(true);
        *self.prompt_input.get_mut() = input;
        Update::redraw()
    }

    fn scroll(&mut self, action: &VirtualListAction<ItemKey>) -> Update<BrowserMessage> {
        self.list.get_mut().apply_action(action);
        self.scroll_update()
    }

    fn handle_terminal(&mut self, event: &Event) -> Update<BrowserMessage> {
        match event {
            Event::Resize(size) => {
                // The runtime already resizes and resets the presenter; the
                // list keeps its keyed position across the reflow.
                self.terminal_size = *size;
                self.pointer = PointerState::default();
                if self.render_mode == RenderMode::Visual {
                    return self.visual_request(VisualRequest::Snapshot);
                }
                Update::redraw()
            }
            Event::Key(stroke) if stroke.modifiers.ctrl && stroke.key == KeyCode::Char('c') => {
                Update::exit()
            }
            _ if self.overlay.is_some() => self.handle_overlay_event(event),
            Event::Mouse(_) if matches!(self.prompt, Some(PromptState::ConfirmCloseAll)) => {
                self.handle_confirm_event(event)
            }
            Event::Key(_) | Event::Paste(_) if self.prompt.is_some() => {
                self.handle_prompt_event(event)
            }
            _ if self.menu.is_some() => self.handle_menu_event(event),
            Event::Key(_) | Event::Paste(_) if self.omnibox.editing => {
                self.handle_omnibox_event(event)
            }
            Event::Key(_) | Event::Paste(_) if self.find.focused => self.handle_find_event(event),
            Event::Key(stroke) if self.visual_typing() => self.handle_visual_typing(*stroke),
            Event::Paste(text) if self.visual_typing() => {
                self.visual_input(InputEvent::Text { text: text.clone() })
            }
            Event::Key(stroke) if self.hints.is_some() => self.handle_hint_key(*stroke),
            Event::Key(stroke) => self.handle_unprompted_key(*stroke),
            Event::Mouse(mouse) => self.handle_mouse(*mouse),
            Event::Paste(_) | Event::Focus(_) | Event::Tick | Event::User(_) => Update::none(),
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) -> Update<BrowserMessage> {
        if let Some(update) = self.handle_chrome_mouse(mouse) {
            return update;
        }
        if let Some(update) = self.handle_console_mouse(mouse) {
            return update;
        }
        if let Some(update) = self.handle_visual_mouse(mouse) {
            return update;
        }
        let route = self.interaction_router.route(Event::Mouse(mouse));
        if matches!(mouse.kind, MouseEventKind::Move) {
            return self.hover_link(mouse.position);
        }
        if matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left)) {
            // Links and controls sit inside list items whose own hit regions
            // cover them, so test the click against the targets directly.
            let target = self
                .target_regions
                .iter()
                .rev()
                .find(|(_, area)| area.contains(mouse.position))
                .map(|(focus, _)| *focus);
            if let Some(focus) = target {
                self.focus = Some(focus);
                return self.activate(focus);
            }
        }
        drop(route);
        if self.route_to_list(mouse) {
            return self.scroll_update();
        }
        Update::none()
    }

    /// Route a mouse event to the document list (wheel, scrollbar drag).
    fn route_to_list(&mut self, mouse: MouseEvent) -> bool {
        let Some((body, layout)) = self.body.borrow().clone() else {
            return false;
        };
        if !body.contains(mouse.position) {
            return false;
        }
        let local = MouseEvent {
            position: Point::new(mouse.position.x - body.x, mouse.position.y - body.y),
            ..mouse
        };
        let handled = {
            let source = self.source();
            let list = self.list_component(&source);
            list.event(&Event::Mouse(local), &layout, &mut EventCx::new(&layout))
                .is_handled()
        };
        // Activation of whole items is not used: targets are hit regions.
        let _ = self.list.get_mut().drain_actions().count();
        handled
    }

    fn handle_unprompted_key(&mut self, stroke: KeyStroke) -> Update<BrowserMessage> {
        if let Some(update) = self.handle_console_key(stroke) {
            return update;
        }
        if stroke.key == KeyCode::Escape && self.preview.take().is_some() {
            self.status.clear();
            return Update::redraw();
        }
        if stroke.key == KeyCode::Escape && self.find.open {
            self.find.close();
            return Update::redraw();
        }
        if stroke.key == KeyCode::Escape {
            if self.render_mode == RenderMode::Visual
                && let Some(visual) = self.visual.as_mut()
                && visual.state.focus.take().is_some()
            {
                // (The page may close a dialog or a menu with it first.)
                let events = dom_key(stroke).into_iter();
                return self.visual_request(VisualRequest::Input(
                    events.chain([InputEvent::Focus { node: None }]).collect(),
                ));
            }
            if self.focus.take().is_some() || !self.search_query.is_empty() {
                self.search_query.clear();
                if let Some(visual) = self.visual.as_mut() {
                    visual.clear_matches();
                }
                self.search_position = None;
                self.refresh_search_marks();
                return Update::redraw();
            }
            if self.render_mode == RenderMode::Visual
                && self.visual.is_some()
                && let Some(event) = dom_key(stroke)
            {
                return self.visual_input(event);
            }
            return Update::none();
        }
        let action = self.keymap.resolve(stroke);
        self.key_action(action)
    }

    fn key_action(&mut self, action: Option<KeyAction>) -> Update<BrowserMessage> {
        let Some(action) = action else {
            return Update::none();
        };
        if action == KeyAction::PageConsole {
            return self.toggle_console();
        }
        if self.preview.is_some() {
            return self.preview_key_action(action);
        }
        if action == KeyAction::PrintPreview {
            let cols = content_area(self.layout().body).width.max(1);
            return self.action(BrowserAction::PrintPreview { cols });
        }
        if self.visual_active()
            && let Some(update) = self.visual_key_action(action)
        {
            return update;
        }
        match action {
            KeyAction::Quit => Update::exit(),
            KeyAction::NewTab => self.focus_omnibox(true),
            KeyAction::OpenMenu => self.open_menu(),
            // Handled before (the print preview's own keys).
            KeyAction::PrintPreview | KeyAction::PageConsole => Update::none(),
            KeyAction::SelectTab(number) => self.select_tab(number),
            KeyAction::Reload if self.is_loading() => self.stop_loading(),
            KeyAction::NextTab => self.action(BrowserAction::NextTab),
            KeyAction::PreviousTab => self.action(BrowserAction::PreviousTab),
            KeyAction::ScrollDown => self.scroll(&scroll_rows(1)),
            KeyAction::ScrollUp => self.scroll(&scroll_rows(-1)),
            KeyAction::PageDown => self.scroll(&VirtualListAction::PageRequested(1)),
            KeyAction::PageUp => self.scroll(&VirtualListAction::PageRequested(-1)),
            KeyAction::Top => self.scroll(&VirtualListAction::EdgeRequested(Edge::Top)),
            KeyAction::Bottom => self.scroll(&VirtualListAction::EdgeRequested(Edge::Bottom)),
            KeyAction::CycleRenderMode => self.cycle_render_mode(),
            KeyAction::OpenUrl => self.focus_omnibox(false),
            KeyAction::Search => self.open_find(),
            KeyAction::SearchNext => self.repeat_search(false),
            KeyAction::SearchPrevious => self.repeat_search(true),
            KeyAction::NextAction => self.move_focus(true),
            KeyAction::PreviousAction => self.move_focus(false),
            KeyAction::Activate => self
                .focus
                .map_or_else(Update::none, |focus| self.activate(focus)),
            KeyAction::FollowHint => self.start_hints(),
            KeyAction::CloseAllTabs => {
                let mut actions = ActionRowState::default();
                actions.set_focused(Some(0));
                self.confirm_actions.set(actions);
                self.open_prompt(PromptState::ConfirmCloseAll, "")
            }
            KeyAction::CloseTab => self.action(BrowserAction::CloseTab),
            KeyAction::Back => self.action(BrowserAction::Back),
            KeyAction::Forward => self.action(BrowserAction::Forward),
            KeyAction::Reload => self.action(BrowserAction::Reload),
            KeyAction::ToggleHelp => {
                self.overlay = Some(Overlay::Help);
                Update::redraw()
            }
        }
    }

    /// Every focusable target in document order with the item that shows it.
    fn focus_targets(&self) -> Vec<(ItemKey, Focus)> {
        let mut targets = Vec::new();
        for item in self.document.items() {
            match &item.kind {
                ItemKind::Region { .. } => {
                    if let ItemKey::Region(first) = item.key {
                        targets.push((item.key, Focus::Region(first)));
                    }
                }
                ItemKind::Block(index) => {
                    let block = &self.page.blocks[*index];
                    match &block.kind {
                        BlockKind::Control(_) => {
                            if let Some(control) = self.document.control(block.id) {
                                targets.push((item.key, Focus::Control(control.id)));
                            }
                        }
                        BlockKind::Disclosure { .. } => {
                            targets.push((item.key, Focus::Disclosure(block.id)));
                        }
                        BlockKind::Media(media) if media.action_id.is_some() => {
                            targets.push((item.key, Focus::Media(block.id)));
                        }
                        _ => targets.extend(
                            self.document
                                .links()
                                .iter()
                                .filter(|link| link.block == block.id)
                                .map(|link| (item.key, Focus::Link(link.id))),
                        ),
                    }
                }
            }
        }
        targets
    }

    fn focus_exists(&self, focus: Focus) -> bool {
        self.focus_targets()
            .iter()
            .any(|(_, target)| *target == focus)
    }

    /// Move focus to the next or previous target, starting from the view
    /// when nothing is focused, and scroll it into view.
    fn move_focus(&mut self, forward: bool) -> Update<BrowserMessage> {
        let targets = self.focus_targets();
        if targets.is_empty() {
            self.notify("Nothing to focus on this page", ToastSeverity::Info);
            return Update::redraw();
        }
        let current = self
            .focus
            .and_then(|focus| targets.iter().position(|(_, target)| *target == focus));
        let next = match current {
            Some(index) if forward => (index + 1) % targets.len(),
            Some(index) => (index + targets.len() - 1) % targets.len(),
            None => {
                let visible = self.visible_targets.first().map(|(focus, _)| *focus);
                let start = visible
                    .and_then(|focus| targets.iter().position(|(_, target)| *target == focus));
                match (start, forward) {
                    (Some(index), true) => index,
                    (Some(index), false) => index.checked_sub(1).unwrap_or(targets.len() - 1),
                    (None, true) => 0,
                    (None, false) => targets.len() - 1,
                }
            }
        };
        let (key, focus) = targets[next];
        self.focus = Some(focus);
        self.reveal(key);
        self.status.clear();
        self.scroll_update()
    }

    fn start_hints(&mut self) -> Update<BrowserMessage> {
        if self.visual_active() {
            return self.start_visual_hints();
        }
        if self.visible_targets.is_empty() {
            self.notify("No links or controls in view", ToastSeverity::Info);
            return Update::redraw();
        }
        let labels = hint_labels(self.visible_targets.len());
        self.hints = Some(HintState {
            hints: self
                .visible_targets
                .iter()
                .zip(labels)
                .map(|((target, at), label)| Hint {
                    label,
                    target: HintTarget::Page(*target),
                    at: *at,
                })
                .collect(),
            typed: String::new(),
        });
        self.status = "follow: type a hint, Esc to cancel".to_string();
        Update::redraw()
    }

    fn handle_hint_key(&mut self, stroke: KeyStroke) -> Update<BrowserMessage> {
        let Some(hints) = self.hints.as_mut() else {
            return Update::none();
        };
        match stroke.key {
            KeyCode::Escape => {
                self.hints = None;
                self.status.clear();
                return Update::redraw();
            }
            KeyCode::Backspace => {
                hints.typed.pop();
                return Update::redraw();
            }
            KeyCode::Char(ch) if ch.is_ascii_alphabetic() => {
                hints.typed.push(ch.to_ascii_lowercase());
            }
            _ => return Update::none(),
        }
        let typed = hints.typed.clone();
        if let Some(hint) = hints.hints.iter().find(|hint| hint.label == typed) {
            let target = hint.target;
            self.hints = None;
            self.status.clear();
            return match target {
                HintTarget::Page(target) => {
                    self.focus = Some(target);
                    self.activate(target)
                }
                HintTarget::Visual(node) => self.activate_visual_hint(node),
            };
        }
        if !hints
            .hints
            .iter()
            .any(|hint| hint.label.starts_with(&typed))
        {
            self.hints = None;
            self.notify("No such hint", ToastSeverity::Warning);
        }
        Update::redraw()
    }

    fn activate(&mut self, target: Focus) -> Update<BrowserMessage> {
        match target {
            Focus::Link(link_id) => {
                let action_id = self
                    .document
                    .link(link_id)
                    .and_then(|link| link.action_id.clone());
                self.action(BrowserAction::FollowLink { link_id, action_id })
            }
            Focus::Control(control_id) => self.activate_control(control_id),
            Focus::Disclosure(block) | Focus::Media(block) => self
                .block_action_id(block)
                .map_or_else(Update::none, |action_id| {
                    self.action(BrowserAction::ActivateAction(action_id))
                }),
            Focus::Region(first) => {
                self.expanded.insert(first);
                self.rebuild_document();
                Update::redraw()
            }
        }
    }

    fn activate_control(&mut self, control_id: u32) -> Update<BrowserMessage> {
        let Some(control) = self.document.control_by_id(control_id).cloned() else {
            return Update::none();
        };
        let kind = self.page.blocks.iter().find_map(|block| match &block.kind {
            BlockKind::Control(found) if block.id == control.block => {
                Some((found.kind, found.value.clone()))
            }
            _ => None,
        });
        match kind {
            Some((
                kind @ (ControlKind::TextInput
                | ControlKind::TextArea
                | ControlKind::Password
                | ControlKind::Select),
                value,
            )) => {
                let initial = if kind == ControlKind::Password {
                    String::new()
                } else {
                    value
                };
                self.open_prompt(
                    PromptState::ControlInput {
                        control_id,
                        action_id: control.action_id,
                    },
                    &initial,
                )
            }
            _ => self.action(BrowserAction::ClickControl {
                control_id,
                action_id: control.action_id,
            }),
        }
    }

    fn block_action_id(&self, id: BlockId) -> Option<ActionId> {
        self.page
            .blocks
            .iter()
            .find(|block| block.id == id)
            .and_then(|block| match &block.kind {
                BlockKind::Disclosure { action_id, .. } => action_id.clone(),
                BlockKind::Media(media) => media.action_id.clone(),
                _ => None,
            })
    }

    /// Items whose text contains the search query, in document order.
    fn search_hits(&self) -> Vec<ItemKey> {
        if self.search_query.is_empty() {
            return Vec::new();
        }
        self.document
            .items()
            .iter()
            .filter(|item| match item.kind {
                ItemKind::Block(index) => self.page.blocks[index]
                    .plain_text()
                    .to_lowercase()
                    .contains(&self.search_query),
                ItemKind::Region { .. } => false,
            })
            .map(|item| item.key)
            .collect()
    }

    fn refresh_search_marks(&mut self) {
        let style = self.theme.search_match;
        self.search_marks = self
            .search_hits()
            .into_iter()
            .map(|key| ScrollbarMark {
                position: ScrollbarMarkPosition::Item(key),
                style,
                symbol: None,
                over_thumb: true,
            })
            .collect();
    }

    fn search(&mut self, reverse: bool, from_view: bool) -> Update<BrowserMessage> {
        let hits = self.search_hits();
        if hits.is_empty() {
            self.set_match(None, 0);
            return Update::redraw();
        }
        // Step from the selected match when there is one, so n and N walk
        // the matches in order even when several are in view.
        if !from_view
            && let Some((Some(index), count)) = self.search_position
            && count == hits.len()
        {
            let index = if reverse {
                (index + count - 1) % count
            } else {
                (index + 1) % count
            };
            let position = self.anchor_at(hits[index]);
            self.list.get_mut().set_position(position);
            self.set_match(Some(index), count);
            return self.scroll_update();
        }
        let list = self.list.get_mut();
        let current = list.resolved().map(|resolved| resolved.top_offset);
        let offset_of = |key: &ItemKey| list.item_offset(key);
        let target = match current {
            Some(top) if reverse => hits
                .iter()
                .rev()
                .find(|key| offset_of(key).is_some_and(|offset| offset < top))
                .or_else(|| hits.last()),
            Some(top) => hits
                .iter()
                .find(|key| {
                    offset_of(key).is_some_and(|offset| {
                        if from_view {
                            offset >= top
                        } else {
                            offset > top
                        }
                    })
                })
                .or_else(|| hits.first()),
            None => hits.first(),
        }
        .copied();
        if let Some(key) = target {
            let index = hits.iter().position(|hit| *hit == key).unwrap_or(0);
            let position = self.anchor_at(key);
            self.list.get_mut().set_position(position);
            self.set_match(Some(index), hits.len());
        }
        self.scroll_update()
    }

    fn repeat_search(&mut self, reverse: bool) -> Update<BrowserMessage> {
        if self.search_query.is_empty() {
            return self.open_find();
        }
        self.search(reverse, false)
    }

    fn handle_prompt_event(&mut self, event: &Event) -> Update<BrowserMessage> {
        let Some(prompt) = &self.prompt else {
            return Update::none();
        };
        if !prompt.is_editable() {
            return self.handle_confirm_event(event);
        }
        if matches!(event, Event::Key(stroke) if stroke.key == KeyCode::Escape) {
            self.prompt = None;
            return Update::redraw();
        }
        match TextInputControl::new(&PROMPT_POLICY).handle_event(self.prompt_input.get_mut(), event)
        {
            TextInputOutcome::Submitted => self.submit_prompt(),
            TextInputOutcome::Edited | TextInputOutcome::Redraw => Update::redraw(),
            TextInputOutcome::Ignored | TextInputOutcome::EdgeUp | TextInputOutcome::EdgeDown => {
                Update::none()
            }
        }
    }

    /// Close-all confirmation: `y`/`n`/Escape shortcuts, arrow focus and
    /// Enter/Space activation through BMUX's action row, and button clicks.
    fn handle_confirm_event(&mut self, event: &Event) -> Update<BrowserMessage> {
        if let Event::Key(stroke) = event {
            match stroke.key {
                KeyCode::Char('y') => return self.confirm_close_all(true),
                KeyCode::Char('n') | KeyCode::Escape => return self.confirm_close_all(false),
                _ => {}
            }
        }
        if let Event::Mouse(mouse) = event {
            let route = self.interaction_router.route(Event::Mouse(*mouse));
            if matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left))
                && let Some(target) = route.target
                && let Some(id) = target.as_str().strip_prefix(CONFIRM_ACTIONS_PREFIX)
            {
                let confirmed = id == CONFIRM_CLOSE_ALL;
                return self.confirm_close_all(confirmed);
            }
            return Update::none();
        }
        let actions = confirm_close_all_actions();
        let mut state = self.confirm_actions.get();
        let outcome = ActionRow::new(&actions)
            .policy(ActionRowPolicy::roving())
            .handle_event(Rect::default(), &mut state, event);
        self.confirm_actions.set(state);
        match outcome {
            ActionRowOutcome::Activated { id, .. } => {
                self.confirm_close_all(id == CONFIRM_CLOSE_ALL)
            }
            outcome if outcome.needs_redraw() => Update::redraw(),
            _ => Update::none(),
        }
    }

    fn confirm_close_all(&mut self, confirmed: bool) -> Update<BrowserMessage> {
        self.prompt = None;
        if confirmed {
            self.action(BrowserAction::CloseAllTabs)
        } else {
            self.notify("Kept all tabs open", ToastSeverity::Info);
            Update::redraw()
        }
    }

    fn submit_prompt(&mut self) -> Update<BrowserMessage> {
        let input = self.prompt_text();
        match self.prompt.take() {
            Some(PromptState::ControlInput {
                control_id,
                action_id,
            }) => self.action(BrowserAction::InputControl {
                control_id,
                action_id,
                text: input,
            }),
            Some(PromptState::ConfirmCloseAll) | None => Update::redraw(),
        }
    }

    /// Search the page for `query` (lowercased): select the first match from
    /// the view, or, in visual mode, ask the engine for the matches and jump
    /// to the first one when its frame arrives.
    fn run_search(&mut self, query: &str) -> Update<BrowserMessage> {
        let query = query.trim().to_lowercase();
        if query == self.search_query && !query.is_empty() && self.search_position.is_some() {
            return Update::redraw();
        }
        self.search_query = query;
        self.refresh_search_marks();
        if self.search_query.is_empty() {
            self.search_position = None;
            if let Some(visual) = self.visual.as_mut() {
                visual.clear_matches();
            }
            return Update::redraw();
        }
        if self.visual_active() {
            if let Some(visual) = self.visual.as_mut() {
                visual.clear_matches();
            }
            self.search_position = None;
            self.sync.find_jump = Some(self.search_query.clone());
            return self.visual_request(VisualRequest::Snapshot);
        }
        self.search(false, true)
    }

    /// Record the selected match `found` of `count`: the find bar shows it,
    /// and a toast does when the bar is closed.
    fn set_match(&mut self, found: Option<usize>, count: usize) {
        self.search_position = Some((found, count));
        if !self.find.open {
            let text = found.map_or_else(
                || format!("No matches for “{}”", self.search_query),
                |index| format!("Match {} of {count}", index + 1),
            );
            self.notify_in("find", text, ToastSeverity::Info);
        }
        self.status = match_status(found, count, &self.search_query);
    }

    /// Scrolling is local: redraw immediately and, once the view moved far
    /// enough, schedule a debounced, replaceable browser sync.
    fn scroll_update(&mut self) -> Update<BrowserMessage> {
        let y_px = self.top_page_y();
        if y_px.abs_diff(self.synced_y) < SCROLL_SYNC_THRESHOLD_PX {
            return Update::redraw();
        }
        self.synced_y = y_px;
        let Some(effect) = self.effect.as_ref() else {
            return Update::redraw();
        };
        Update::redraw().with_command(effect(
            BrowserAction::ScrollTo(y_px),
            self.request_generation,
            self.client_view(),
        ))
    }

    pub(crate) fn client_view(&self) -> ClientView {
        ClientView {
            size: self.terminal_size,
            scroll_row: (self.render_mode == RenderMode::Visual).then(|| self.view_row()),
        }
    }

    /// The document row at the top of the page in visual mode: the first, for a new one.
    fn view_row(&self) -> u32 {
        (self.visual.as_ref()).map_or(0, |visual| visual.state.scroll_row)
    }

    fn action(&mut self, action: BrowserAction) -> Update<BrowserMessage> {
        self.pending_action = Some(action.clone());
        self.hints = None;
        let Some(effect) = self.effect.clone() else {
            return Update::redraw();
        };
        if !matches!(
            action,
            BrowserAction::PrintPreview { .. } | BrowserAction::CloseBackgroundTab(_)
        ) {
            // (Another page is on its way.)
            self.settling = None;
            self.settled_page = None;
        }
        let generation = self.begin_request(action_status(&action));
        Update::redraw()
            .with_command(effect(action, generation, self.client_view()))
            .with_subscription(loading_subscription(generation, self.spinner.interval()))
    }
}

impl BrowserProgram {
    /// Whether the visual page is shown.
    fn visual_active(&self) -> bool {
        self.render_mode == RenderMode::Visual && self.visual.is_some()
    }

    /// Whether keys go to the visual page's focused text control.
    fn visual_typing(&self) -> bool {
        self.visual_active() && self.visual.as_ref().is_some_and(|visual| visual.typing)
    }

    fn visual_rows(&self) -> u32 {
        u32::from(self.layout().body.height.max(1))
    }

    /// Cycle reader → page → visual. Entering visual mode asks the daemon
    /// for the layout; leaving it refreshes the semantic page when visual
    /// input may have changed the document.
    fn cycle_render_mode(&mut self) -> Update<BrowserMessage> {
        self.switch_render_mode(self.render_mode.next())
    }

    /// Show the page in `mode` and make it the preference.
    fn switch_render_mode(&mut self, mode: RenderMode) -> Update<BrowserMessage> {
        if mode == self.render_mode {
            return Update::none();
        }
        let leaving_visual = self.render_mode == RenderMode::Visual;
        self.render_mode = mode;
        self.preferred_mode = self.render_mode;
        self.rebuild_document();
        self.status = format!("{} mode", self.render_mode.label());
        self.pointer.link = None;
        if self.render_mode == RenderMode::Visual {
            return self.visual_request(VisualRequest::Snapshot);
        }
        if leaving_visual {
            self.sync.pending.clear();
            if std::mem::take(&mut self.sync.semantic_stale) {
                return self.action(BrowserAction::LoadActiveSnapshot);
            }
        }
        Update::redraw()
    }

    /// Send a visual request, or queue it behind the one in flight (input
    /// keeps its order; a layout request is merged into the next one).
    fn visual_request(&mut self, request: VisualRequest) -> Update<BrowserMessage> {
        self.visual_request_drawing(request, Update::redraw())
    }

    /// Poll for the page's next frame (its timers and scripts run in the
    /// daemon): nothing changes on screen until the frame arrives.
    fn visual_poll(&mut self) -> Update<BrowserMessage> {
        self.visual_request_drawing(VisualRequest::Snapshot, Update::none())
    }

    /// Send `request` (or queue it behind the one in flight), with `draw` as
    /// the update to the screen meanwhile.
    fn visual_request_drawing(
        &mut self,
        request: VisualRequest,
        draw: Update<BrowserMessage>,
    ) -> Update<BrowserMessage> {
        if let VisualRequest::Input(_) = &request {
            self.sync.semantic_stale = true;
        }
        if self.loading && request == VisualRequest::Snapshot {
            // A page is opening (the startup URL, a new tab, a navigation):
            // the daemon's active tab is still the previous one, a tab
            // restored from the saved session, say, so a layout asked for
            // now (on a resize) would show that page. The new page's
            // arrival asks for its layout.
            self.sync.refresh = true;
            return draw;
        }
        if self.sync.in_flight {
            match request {
                VisualRequest::Snapshot => self.sync.refresh = true,
                VisualRequest::Input(events) => self.sync.pending.extend(events),
                VisualRequest::RevealMatch(key) => self.sync.pending_reveal = Some(key),
            }
            return draw;
        }
        let content = content_area(self.layout().body);
        let find = (!self.search_query.is_empty()).then(|| self.search_query.clone());
        self.sync.in_flight_find.clone_from(&find);
        let images = self
            .visual
            .as_ref()
            .and_then(|visual| visual.raster_want(u32::from(content.height.max(1))));
        if let Some(images) = &images {
            self.sync.raster_asked.extend(images.want.iter().copied());
        }
        let action = BrowserAction::Visual {
            request,
            cols: content.width.max(1),
            rows: content.height.max(1),
            base: self.visual.as_ref().map(|visual| visual.base.clone()),
            scroll_row: Some(self.view_row()),
            find,
            images,
        };
        self.pending_action = Some(action.clone());
        let Some(effect) = self.effect.clone() else {
            return draw;
        };
        self.sync.generation = self.sync.generation.saturating_add(1);
        self.sync.in_flight = true;
        self.sync.told_row = Some(self.view_row());
        self.sync.refresh = false;
        draw.with_command(effect(action, self.sync.generation, self.client_view()))
    }

    fn visual_input(&mut self, event: InputEvent) -> Update<BrowserMessage> {
        self.visual_request(VisualRequest::Input(vec![event]))
    }

    fn visual_loaded(&mut self, loaded: VisualLoaded) -> Update<BrowserMessage> {
        self.sync.in_flight = false;
        // The daemon keeps polling a page for a while after input (for its
        // scripts): a frame that changes nothing shown needs no redraw.
        let before = self.visual_view();
        let rows = self.visual_rows();
        let visual = self
            .visual
            .get_or_insert_with(|| VisualPage::new(loaded.base.clone()));
        visual.set_graphics(self.graphics);
        let stepping = visual.stepping;
        visual.update(&loaded, rows);
        if stepping && visual.typing {
            self.status = "typing: Esc to stop, Tab for the next field".to_string();
        }
        self.visual_header = Some((loaded.title.clone(), loaded.url.clone()));
        let find = self.sync.in_flight_find.take();
        if find.is_some() && self.sync.find_jump == find {
            self.sync.find_jump = None;
            let found = visual.select_match(rows, false, true);
            let count = visual.matches.len();
            let hidden = visual.hidden_selection();
            self.set_match(found, count);
            if let Some(key) = hidden {
                return self.visual_request(VisualRequest::RevealMatch(key));
            }
        }
        if !loaded.tabs.is_empty() {
            self.set_tabs(loaded.tabs);
        }
        if loaded.navigated {
            self.history.record(&loaded.url, &loaded.title);
            self.pointer.link = None;
            if loaded.url != self.page.url {
                self.drop_page_notice();
            }
        }
        if let Some(notice) = loaded.notice {
            self.notify_of_page(&notice);
        } else if loaded.navigated {
            self.status = loaded.title;
        }
        if loaded.navigated {
            // Input typed for the old document does not apply to the new one.
            self.sync.pending.clear();
            self.sync.raster_asked.clear();
            self.sync.semantic_stale = true;
        }
        if !self.sync.pending.is_empty() {
            let events = std::mem::take(&mut self.sync.pending);
            return self.visual_request(VisualRequest::Input(events));
        }
        if let Some(key) = self.sync.pending_reveal.take() {
            return self.visual_request(VisualRequest::RevealMatch(key));
        }
        if self.sync.refresh {
            return self.visual_request(VisualRequest::Snapshot);
        }
        if self.wants_rasters() || self.has_scrolled() {
            return self.visual_request(VisualRequest::Snapshot);
        }
        let redraw = if before.is_some() && before == self.visual_view() {
            Update::none()
        } else {
            Update::redraw()
        };
        if let Some(wake) = loaded.wake {
            // The page's timers run in the daemon, which says when there is a frame to get.
            self.sync.semantic_stale = true;
            let generation = self.sync.generation;
            let action = BrowserAction::VisualWait {
                tab: loaded.tab,
                frame: loaded.base.frame,
                wake,
            };
            return redraw.with_command(self.effect.as_ref().map_or_else(
                || visual_tick(wake, generation),
                |effect| effect(action, generation, self.client_view()),
            ));
        }
        redraw
    }

    /// What the visual page shows (to tell frames that change nothing).
    fn visual_view(&self) -> Option<VisualView> {
        let visual = self.visual.as_ref()?;
        Some(VisualView {
            snapshot: Arc::clone(&visual.base.snapshot),
            state: visual.state,
            typing: visual.typing,
            matches: visual.matches.clone(),
            current_match: visual.current_match,
            rasters: visual.raster_hashes.clone(),
            status: self.status.clone(),
            header: self.visual_header.clone(),
            tabs: self.tabs.len(),
        })
    }

    fn visual_failed(&mut self, message: String) -> Update<BrowserMessage> {
        self.sync.in_flight = false;
        self.sync.pending.clear();
        if self.render_mode == RenderMode::Visual {
            // The tab cannot be shown visually (a CDP tab, say): go back to
            // reading it.
            self.render_mode = RenderMode::Reader;
            self.visual = None;
            self.rebuild_document();
        }
        // A layout asked for while the first page still opens finds no tab;
        // the page's arrival asks again.
        if !self.loading && !self.tabs.is_empty() {
            self.notify(message, ToastSeverity::Warning);
        } else {
            self.status = message;
        }
        Update::redraw()
    }

    /// Whether islands in view have no pixels yet and were not asked for.
    fn wants_rasters(&self) -> bool {
        let rows = u32::from(content_area(self.layout().body).height.max(1));
        self.visual_active()
            && self.visual.as_ref().is_some_and(|visual| {
                visual
                    .missing_rasters(rows)
                    .iter()
                    .any(|island| !self.sync.raster_asked.contains(island))
            })
    }

    /// After scrolling the visual page: ask for the pixels of islands that
    /// came into view.
    fn fetch_rasters_after(&mut self, update: Update<BrowserMessage>) -> Update<BrowserMessage> {
        if self.wants_rasters() || self.wants_window() || self.has_scrolled() {
            return self.visual_request(VisualRequest::Snapshot);
        }
        update
    }

    /// Whether the view scrolled since the daemon was told where it is.
    fn has_scrolled(&self) -> bool {
        self.sync.told_row.is_some_and(|row| row != self.view_row())
    }

    /// Whether the view scrolled near the edge of the root content rows the
    /// frame lists (the daemon lists those around the view): ask for the rows
    /// around it now, before it reaches rows the frame leaves out.
    fn wants_window(&self) -> bool {
        let rows = self.visual_rows().max(1);
        let Some(visual) = self.visual.as_ref() else {
            return false;
        };
        let snapshot = &visual.base.snapshot;
        let Some(listed) = snapshot.root_rows.as_ref() else {
            return false;
        };
        let top = visual.state.scroll_row;
        let bottom = top.saturating_add(rows);
        let slack = rows / 2;
        (listed.start > 0 && top < listed.start.saturating_add(slack))
            || (listed.end < snapshot.rows && bottom.saturating_add(slack) > listed.end)
    }

    /// The document scroll a scrolling key means on a page that scrolls
    /// panes of its own (its content scrolls inside `overflow: auto` boxes,
    /// as on pages whose `<html>` and `<body>` fill the viewport): the
    /// document scrolls the focused or main pane, and hands back what it
    /// cannot take for this view to scroll. `None` for other keys, and on
    /// pages without panes, which scroll this view directly.
    fn document_scroll_for(&self, action: KeyAction) -> Option<InputEvent> {
        use bmux_html_models::ScrollGranularity::{Document, Line, Page};
        let visual = self.visual.as_ref()?;
        if !visual.scrolls_itself() {
            return None;
        }
        let (delta_rows, granularity) = match action {
            KeyAction::ScrollDown => (1, Line),
            KeyAction::ScrollUp => (-1, Line),
            KeyAction::PageDown => (1, Page),
            KeyAction::PageUp => (-1, Page),
            KeyAction::Top => (-1, Document),
            KeyAction::Bottom => (1, Document),
            _ => return None,
        };
        // To the start or the end: the main pane's, unless an element has
        // focus (its own scroll chain goes first). Without a point, a pane
        // already at its end would pass the scroll on to the next pane.
        let point = (granularity == Document && visual.state.focus.is_none())
            .then(|| visual.main_pane_point(self.visual_rows()))
            .flatten();
        Some(InputEvent::Scroll {
            point,
            delta_cols: 0,
            delta_rows,
            granularity,
        })
    }

    /// Wheel scrolling and clicks on the visual page.
    fn handle_visual_mouse(&mut self, mouse: MouseEvent) -> Option<Update<BrowserMessage>> {
        if !self.visual_active() {
            return None;
        }
        let body = self.layout().body;
        if !body.contains(mouse.position) {
            return None;
        }
        if let (MouseEventKind::ScrollUp | MouseEventKind::ScrollDown, Some(visual)) =
            (mouse.kind, self.visual.as_ref())
            && visual.scrolls_itself()
        {
            // The pane under the pointer scrolls (or the page, with what the
            // pane can't take).
            let point = visual.document_point_at(body, mouse.position)?;
            let rows = bmux_html_view::WHEEL_ROWS;
            return Some(self.visual_input(InputEvent::Wheel {
                point,
                delta_cols: 0,
                delta_rows: if mouse.kind == MouseEventKind::ScrollUp {
                    -rows
                } else {
                    rows
                },
                modifiers: bmux_html_models::Modifiers::default(),
            }));
        }
        let rows = self.visual_rows();
        let visual = self.visual.as_mut()?;
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                visual.scroll_by(rows, -i64::from(bmux_html_view::WHEEL_ROWS));
                Some(self.fetch_rasters_after(Update::redraw()))
            }
            MouseEventKind::ScrollDown => {
                visual.scroll_by(rows, i64::from(bmux_html_view::WHEEL_ROWS));
                Some(self.fetch_rasters_after(Update::redraw()))
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let link = visual.link_at(body, mouse.position).map(str::to_string);
                let click = self.visual.as_ref()?.click_at(body, mouse.position)?;
                let update = self.visual_input(click);
                Some(match link {
                    Some(href) => {
                        self.status = href;
                        self.start_visual_loading(update)
                    }
                    None => update,
                })
            }
            MouseEventKind::Move => {
                let link = visual.link_at(body, mouse.position).map(str::to_string);
                Some(self.set_hovered_link(link))
            }
            _ => Some(Update::none()),
        }
    }

    /// Label the visual page's links and focus targets in view.
    fn start_visual_hints(&mut self) -> Update<BrowserMessage> {
        let body = self.layout().body;
        let targets = self
            .visual
            .as_ref()
            .map_or_else(Vec::new, |visual| visual.hint_targets(body));
        if targets.is_empty() {
            self.notify("No links or controls in view", ToastSeverity::Info);
            return Update::redraw();
        }
        let labels = hint_labels(targets.len());
        self.hints = Some(HintState {
            hints: targets
                .into_iter()
                .zip(labels)
                .map(|((node, at), label)| Hint {
                    label,
                    target: HintTarget::Visual(node),
                    at,
                })
                .collect(),
            typed: String::new(),
        });
        self.status = "follow: type a hint, Esc to cancel".to_string();
        Update::redraw()
    }

    /// Activate a visual hint: a text field takes focus and keys; anything
    /// else is focused and activated in the document.
    fn activate_visual_hint(&mut self, node: NodeId) -> Update<BrowserMessage> {
        let Some(visual) = self.visual.as_mut() else {
            return Update::none();
        };
        visual.state.focus = Some(node);
        if visual.focused_role() == Some(bmux_html_models::FocusRole::Input) {
            visual.typing = true;
            self.status = "typing: Esc to stop, Tab for the next field".to_string();
            return self.visual_input(InputEvent::Focus { node: Some(node) });
        }
        let href = visual.link_href(node).map(str::to_string);
        let update = self.visual_request(VisualRequest::Input(vec![
            InputEvent::Focus { node: Some(node) },
            InputEvent::Activate { node },
        ]));
        match href {
            Some(href) => {
                self.status = href;
                self.start_visual_loading(update)
            }
            None => update,
        }
    }

    /// Keys while a text control has focus go to the document; Escape stops
    /// typing and Tab moves on.
    fn handle_visual_typing(&mut self, stroke: KeyStroke) -> Update<BrowserMessage> {
        if stroke.modifiers.ctrl && stroke.key == KeyCode::Char('c') {
            return Update::exit();
        }
        match stroke.key {
            KeyCode::Escape => {
                if let Some(visual) = self.visual.as_mut() {
                    visual.typing = false;
                }
                self.status = "visual mode".to_string();
                dom_key(stroke).map_or_else(Update::redraw, |event| self.visual_input(event))
            }
            KeyCode::Tab => self
                .visual_key_action(if stroke.modifiers.shift {
                    KeyAction::PreviousAction
                } else {
                    KeyAction::NextAction
                })
                .unwrap_or_else(Update::none),
            _ => dom_key(stroke).map_or_else(Update::none, |event| self.visual_input(event)),
        }
    }

    /// Key actions that mean something else on the visual page: scrolling
    /// and search are local, focus moves through the page's focus targets
    /// and activation goes to the document.
    /// Daemon tabs changed without the active page changing.
    fn tabs_updated(
        &mut self,
        tabs: Vec<trowser_session_models::TabSummary>,
    ) -> Update<BrowserMessage> {
        self.set_tabs(tabs);
        self.pending_action = None;
        self.status.clear();
        self.loading = false;
        // A layout deferred while the request ran.
        let update = if std::mem::take(&mut self.sync.refresh)
            && self.render_mode == RenderMode::Visual
            && !self.tabs.is_empty()
        {
            self.visual_request(VisualRequest::Snapshot)
        } else {
            Update::redraw()
        };
        self.stop_loading_animation(update)
    }

    /// Show printed `pages` as the print preview.
    fn print_preview_loaded(
        &mut self,
        pages: &[bmux_html_models::LayoutSnapshot],
    ) -> Update<BrowserMessage> {
        self.pending_action = None;
        self.loading = false;
        let count = pages.len();
        let snapshot = crate::visual::stack_pages(pages, 1);
        self.preview = Some(VisualPage::new(crate::visual::VisualBase {
            frame: 0,
            snapshot: std::sync::Arc::new(snapshot),
        }));
        self.status = format!(
            "print preview: {count} page{}, p or Esc to leave",
            if count == 1 { "" } else { "s" },
        );
        let note = self.status.clone();
        self.notify(note, ToastSeverity::Info);
        self.stop_loading_animation(Update::redraw())
    }

    /// Keys while the print preview shows: it scrolls; the preview key, `q` and Esc leave it.
    fn preview_key_action(&mut self, action: KeyAction) -> Update<BrowserMessage> {
        let rows = self.visual_rows();
        let page = i64::from(rows.saturating_sub(2).max(1));
        let Some(preview) = self.preview.as_mut() else {
            return Update::none();
        };
        match action {
            KeyAction::ScrollDown => preview.scroll_by(rows, 1),
            KeyAction::ScrollUp => preview.scroll_by(rows, -1),
            KeyAction::PageDown => preview.scroll_by(rows, page),
            KeyAction::PageUp => preview.scroll_by(rows, -page),
            KeyAction::Top => preview.scroll_to_edge(rows, false),
            KeyAction::Bottom => preview.scroll_to_edge(rows, true),
            KeyAction::PrintPreview | KeyAction::Quit => {
                self.preview = None;
                self.status.clear();
            }
            _ => return Update::none(),
        }
        Update::redraw()
    }

    fn visual_key_action(&mut self, action: KeyAction) -> Option<Update<BrowserMessage>> {
        if let Some(event) = self.document_scroll_for(action) {
            return Some(self.visual_input(event));
        }
        let rows = self.visual_rows();
        let page = i64::from(rows.saturating_sub(2).max(1));
        let visual = self.visual.as_mut()?;
        let update = match action {
            KeyAction::ScrollDown => {
                visual.scroll_by(rows, 1);
                Update::redraw()
            }
            KeyAction::ScrollUp => {
                visual.scroll_by(rows, -1);
                Update::redraw()
            }
            KeyAction::PageDown => {
                visual.scroll_by(rows, page);
                Update::redraw()
            }
            KeyAction::PageUp => {
                visual.scroll_by(rows, -page);
                Update::redraw()
            }
            KeyAction::Top => {
                visual.scroll_to_edge(rows, false);
                Update::redraw()
            }
            KeyAction::Bottom => {
                visual.scroll_to_edge(rows, true);
                Update::redraw()
            }
            KeyAction::NextAction | KeyAction::PreviousAction => {
                let backwards = action == KeyAction::PreviousAction;
                let event = visual.focus_next(backwards);
                self.status = String::new();
                self.visual_input(event)
            }
            KeyAction::Activate => {
                let focus = visual.state.focus?;
                if visual.focused_role() == Some(bmux_html_models::FocusRole::Input) {
                    visual.typing = true;
                    self.status = "typing: Esc to stop, Tab for the next field".to_string();
                    return Some(Update::redraw());
                }
                self.visual_input(InputEvent::Activate { node: focus })
            }
            KeyAction::SearchNext | KeyAction::SearchPrevious => {
                if self.search_query.is_empty() {
                    return Some(self.open_find());
                }
                let found = visual.select_match(rows, action == KeyAction::SearchPrevious, false);
                let count = visual.matches.len();
                let hidden = visual.hidden_selection();
                self.set_match(found, count);
                // A match in a scroll pane: the daemon scrolls the pane to it.
                hidden.map_or_else(Update::redraw, |key| {
                    self.visual_request(VisualRequest::RevealMatch(key))
                })
            }
            _ => return None,
        };
        Some(self.fetch_rasters_after(update))
    }
}

impl BrowserProgram {
    /// A position showing `key`'s content on the first row below the
    /// section headers pinned above it (or, before the list has measured
    /// it, on the top row below its margin).
    fn anchor_at(&self, key: ItemKey) -> ListPosition<ItemKey> {
        let source = self.source();
        let list = self.list.borrow();
        let height = self.viewport_height();
        let pinned = list
            .sticky_inset(&source, &key, height, StickyHeaders::enabled())
            .unwrap_or(0);
        if pinned > 0
            && let Some(position) = list.sticky_reveal_position(
                &source,
                &key,
                height,
                StickyHeaders::enabled(),
                &NoSourceMap,
            )
        {
            return position;
        }
        // Nothing pins above the item: put its content, below its top
        // margin, on the first row.
        let margin = self
            .document
            .index_of(key)
            .map_or(0, |index| self.document.items()[index].margin_top);
        ListPosition::Anchored(ListAnchor::new(key, AnchorOffset::Row(u64::from(margin))))
    }

    /// Scroll so `key` is visible and not under pinned section headers.
    fn reveal(&mut self, key: ItemKey) {
        let height = self.viewport_height();
        self.list.get_mut().ensure_key_visible(&key, height);
        let covered = {
            let source = self.source();
            let list = self.list.borrow();
            match (
                list.item_offset(&key),
                list.resolved(),
                list.sticky_inset(&source, &key, height, StickyHeaders::enabled()),
            ) {
                (Some(offset), Some(resolved), Some(inset)) => {
                    offset < resolved.top_offset.saturating_add(inset)
                }
                _ => false,
            }
        };
        if covered {
            let position = self.anchor_at(key);
            self.list.get_mut().set_position(position);
        }
    }
}

/// A page coordinate in whole non-negative CSS pixels.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to the u32 range and rounded first"
)]
fn page_px(value: f64) -> u32 {
    value.clamp(0.0, f64::from(u32::MAX)).round() as u32
}

fn new_list_state() -> VirtualListState<ItemKey> {
    let mut state = VirtualListState::new(0);
    state.set_page_step(PageStep::ViewportMinus(2));
    state
}

const fn scroll_rows(rows: i64) -> VirtualListAction<ItemKey> {
    VirtualListAction::ScrollRequested {
        rows,
        source: ScrollInputSource::Key,
    }
}

/// The status line after selecting search match `found` of `count`.
fn match_status(found: Option<usize>, count: usize, query: &str) -> String {
    found.map_or_else(
        || format!("not found: {query}"),
        |index| format!("match {} of {count}: {query}", index + 1),
    )
}

/// `count` distinct hint labels, all the same length so none is a prefix
/// of another.
fn hint_labels(count: usize) -> Vec<String> {
    let keys = HINT_KEYS.chars().collect::<Vec<_>>();
    let mut length = 1;
    while keys.len().pow(length) < count {
        length += 1;
    }
    (0..count)
        .map(|mut index| {
            let mut label = Vec::new();
            for _ in 0..length {
                label.push(keys[index % keys.len()]);
                index /= keys.len();
            }
            label.into_iter().rev().collect()
        })
        .collect()
}

/// Ask for the next frame of a visual page after `wake`.
fn visual_tick(wake: Duration, generation: u64) -> Command<BrowserMessage> {
    Command::replace(
        bmux_tui_runtime::CommandKey::new("browser.visual-tick"),
        async move {
            tokio::time::sleep(wake).await;
            Some(BrowserMessage::VisualTick { generation })
        },
    )
}

fn loading_subscription(generation: u64, interval: Duration) -> Subscription<BrowserMessage> {
    Subscription::new(
        SubscriptionKey::new("browser.loading"),
        move |sender| async move {
            loop {
                tokio::time::sleep(interval).await;
                if sender
                    .send(BrowserMessage::LoadingTick { generation })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        },
    )
}

const fn action_status(action: &BrowserAction) -> &'static str {
    match action {
        BrowserAction::LoadActiveSnapshot => "loading active tab",
        BrowserAction::OpenUrl(_) | BrowserAction::NavigateActive(_) => "opening URL",
        BrowserAction::Back => "back",
        BrowserAction::Forward => "forward",
        BrowserAction::Reload => "reloading",
        BrowserAction::ActivateAction(_) => "activating",
        BrowserAction::FollowLink { .. } => "following link",
        BrowserAction::ClickControl { .. } => "clicking control",
        BrowserAction::InputControl { .. } => "inputting text",
        BrowserAction::ScrollTo(_) => "scrolling",
        BrowserAction::SwitchTab(_) | BrowserAction::NextTab | BrowserAction::PreviousTab => {
            "switching tab"
        }
        BrowserAction::CloseTab | BrowserAction::CloseBackgroundTab(_) => "closing tab",
        BrowserAction::CloseAllTabs => "closing all tabs",
        BrowserAction::Visual { .. }
        | BrowserAction::VisualWait { .. }
        | BrowserAction::Console { .. }
        | BrowserAction::Copy(_)
        | BrowserAction::Settle(_)
        | BrowserAction::LookAgain(_) => "rendering",
        BrowserAction::PrintPreview { .. } => "laying out pages",
    }
}

impl Program for BrowserProgram {
    type Message = BrowserMessage;
    type Error = std::convert::Infallible;

    fn update(
        &mut self,
        event: RuntimeEvent<Self::Message>,
    ) -> Result<Update<Self::Message>, Self::Error> {
        let mut update = self.dispatch(event);
        if self.show_settled_page() && update.invalidation == Invalidation::None {
            update.invalidation = Invalidation::Redraw;
        }
        let update = self.follow_console_tab(update);
        Ok(self.finish_update(update))
    }
}

impl BrowserProgram {
    fn dispatch(&mut self, event: RuntimeEvent<BrowserMessage>) -> Update<BrowserMessage> {
        match event {
            RuntimeEvent::Terminal(event) => self.handle_terminal(&event),
            RuntimeEvent::Message(BrowserMessage::StartAction(action)) => self.action(action),
            RuntimeEvent::Message(BrowserMessage::PageLoaded {
                page,
                tabs,
                generation,
            }) if generation == self.request_generation => {
                self.show_new_page(*page);
                self.sync_page_notice();
                self.set_tabs(tabs);
                self.history.record(&self.page.url, &self.page.title);
                if self.tabs.is_empty() {
                    // Every tab closed: nothing is left to show visually.
                    self.visual = None;
                }
                self.pending_action = None;
                self.status.clear();
                self.loading = false;
                self.sync.semantic_stale = false;
                self.visual_header = None;
                if self.preferred_mode == RenderMode::Visual
                    && self.render_mode != RenderMode::Visual
                {
                    // The last page fell back to reader mode; try this one
                    // visually again.
                    self.render_mode = RenderMode::Visual;
                    self.rebuild_document();
                }
                let update = if self.render_mode == RenderMode::Visual && !self.tabs.is_empty() {
                    // A new document (or tab) in visual mode: lay it out.
                    self.visual_request(VisualRequest::Snapshot)
                } else {
                    Update::redraw()
                };
                let update = self.settle_in_background(update);
                self.stop_loading_animation(update)
            }
            RuntimeEvent::Message(BrowserMessage::PageSettled {
                page,
                tabs,
                generation,
                done,
            }) if Some(generation) == self.settling => self.page_settled(page, tabs, done),
            RuntimeEvent::Message(BrowserMessage::TabsUpdated { tabs, generation })
                if generation == self.request_generation =>
            {
                self.tabs_updated(tabs)
            }
            RuntimeEvent::Message(BrowserMessage::ToastTick) => self.expire_toasts(),
            RuntimeEvent::Message(BrowserMessage::ConsoleRead { tab, result }) => {
                self.console_read(&tab, result)
            }
            RuntimeEvent::Message(BrowserMessage::ScrollSynced { page, generation })
                if generation == self.request_generation && !self.loading =>
            {
                self.show_page_again(*page);
                Update::redraw()
            }
            // The spinner frame derives from elapsed time; ticks only request redraws.
            RuntimeEvent::Message(BrowserMessage::LoadingTick { .. }) if self.is_loading() => {
                Update::redraw()
            }
            RuntimeEvent::Message(BrowserMessage::LoadingTick { .. }) => {
                self.stop_loading_animation(Update::none())
            }
            RuntimeEvent::Message(BrowserMessage::VisualLoaded { loaded, generation })
                if generation == self.sync.generation =>
            {
                self.visual_loading = None;
                let update = self.visual_loaded(*loaded);
                self.stop_loading_animation(update)
            }
            RuntimeEvent::Message(BrowserMessage::VisualTick { generation })
                if generation == self.sync.generation
                    && !self.sync.in_flight
                    && self.render_mode == RenderMode::Visual =>
            {
                self.visual_poll()
            }
            RuntimeEvent::Message(BrowserMessage::VisualFailed {
                message,
                generation,
            }) if generation == self.sync.generation => {
                self.visual_loading = None;
                let update = self.visual_failed(message);
                self.stop_loading_animation(update)
            }
            RuntimeEvent::Message(BrowserMessage::PrintPreview { pages, generation })
                if generation == self.request_generation =>
            {
                self.print_preview_loaded(&pages)
            }
            RuntimeEvent::Message(BrowserMessage::Failed {
                message,
                generation,
            }) if generation == self.request_generation => {
                self.pending_action = None;
                self.status.clone_from(&message);
                self.loading = false;
                self.notify(message, ToastSeverity::Error);
                self.stop_loading_animation(Update::redraw())
            }
            RuntimeEvent::Message(_) | RuntimeEvent::Timer(_) => Update::none(),
        }
    }
}

/// What the visual page shows: equal views draw the same.
struct VisualView {
    snapshot: Arc<bmux_html_models::LayoutSnapshot>,
    state: bmux_html_view::HtmlViewState,
    typing: bool,
    matches: Vec<crate::visual::PageMatch>,
    current_match: Option<usize>,
    rasters: BTreeMap<bmux_html_models::IslandId, u64>,
    status: String,
    header: Option<(String, String)>,
    tabs: usize,
}

impl PartialEq for VisualView {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.snapshot, &other.snapshot) || self.snapshot == other.snapshot)
            && self.state == other.state
            && self.typing == other.typing
            && self.matches == other.matches
            && self.current_match == other.current_match
            && self.rasters == other.rasters
            && self.status == other.status
            && self.header == other.header
            && self.tabs == other.tabs
    }
}

#[cfg(test)]
mod tests {
    use crate::RenderMode;
    use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Rect, Size};
    use bmux_tui::paint::PaintCx;
    use bmux_tui_runtime::{Invalidation, Lifecycle, Program, RuntimeEvent};
    use trowser_render::{Block, BlockId, BlockKind, SemanticPage, TextRun};

    use super::{BrowserAction, BrowserMessage, BrowserProgram, hint_labels};
    use crate::items::Focus;

    type Recorded = std::sync::Arc<std::sync::Mutex<Vec<BrowserAction>>>;

    fn page(paragraphs: u32) -> SemanticPage {
        SemanticPage {
            url: "https://example.com/".to_string(),
            title: "Example".to_string(),
            blocks: (1..=paragraphs)
                .map(|id| {
                    let mut block = Block::new(
                        BlockId(id),
                        BlockKind::Paragraph {
                            runs: vec![
                                TextRun::plain(format!("paragraph {id} ")),
                                TextRun::link(format!("link {id}"), format!("https://e/{id}")),
                            ],
                        },
                    );
                    block.layout = Some(trowser_render::BlockLayout {
                        x: 0.0,
                        y: f64::from(id) * 40.0,
                        width: 600.0,
                        height: 20.0,
                    });
                    block
                })
                .collect(),
            ..SemanticPage::default()
        }
    }

    fn program_with(paragraphs: u32) -> (BrowserProgram, Recorded) {
        let mut program = BrowserProgram::new(page(paragraphs), Size::new(40, 12));
        // These tests start from reader mode and cycle into the others.
        program.set_render_mode_preference(crate::RenderMode::Reader);
        let recorded = Recorded::default();
        let sink = std::sync::Arc::clone(&recorded);
        program.set_effect(std::sync::Arc::new(move |action, _, _| {
            sink.lock().unwrap().push(action);
            bmux_tui_runtime::Command::concurrent(async { None })
        }));
        paint(&mut program);
        (program, recorded)
    }

    /// Paint one frame and commit its interactions, as the presenter does.
    fn paint(program: &mut BrowserProgram) -> Buffer {
        let size = program.terminal_size;
        let mut buffer = Buffer::empty(Rect::new(0, 0, size.width, size.height));
        let hits = {
            let mut frame = Frame::new(&mut buffer);
            {
                let mut cx = PaintCx::new(&mut frame);
                program.paint_document(&mut cx, program.layout().body);
            }
            frame.hits().clone()
        };
        program.commit_interactions(hits);
        buffer
    }

    /// Text of a body row, without the list's scrollbar column.
    fn row_text(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area().width - 1)
            .filter_map(|x| buffer.get(bmux_tui::geometry::Point::new(x, y)))
            .map(|cell| cell.symbol.as_str())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    fn key(
        program: &mut BrowserProgram,
        code: KeyCode,
    ) -> bmux_tui_runtime::Update<BrowserMessage> {
        program
            .update(RuntimeEvent::Terminal(bmux_tui::event::Event::Key(
                KeyStroke::simple(code),
            )))
            .unwrap()
    }

    #[test]
    fn paints_the_document_into_the_body() {
        let (mut program, _) = program_with(3);
        let buffer = paint(&mut program);
        let body = program.layout().body;
        assert_eq!(row_text(&buffer, body.y), "paragraph 1 link 1");
        assert_eq!(row_text(&buffer, body.y + 1), "");
        assert_eq!(row_text(&buffer, body.y + 2), "paragraph 2 link 2");
    }

    #[test]
    fn scrolling_is_local_and_syncs_once_far_enough() {
        let (mut program, recorded) = program_with(40);
        let update = key(&mut program, KeyCode::Char('j'));
        assert_eq!(update.invalidation, Invalidation::Redraw);
        assert!(!program.loading, "scrolling must not show loading state");
        paint(&mut program);
        for _ in 0..12 {
            key(&mut program, KeyCode::Char('j'));
            paint(&mut program);
        }
        let synced = recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|action| matches!(action, BrowserAction::ScrollTo(_)))
            .count();
        assert!(synced >= 1, "a long scroll syncs the browser");
        assert!(synced < 13, "syncs are thresholded, not per row");
    }

    #[test]
    fn tab_focuses_links_in_order_and_enter_follows() {
        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Tab);
        assert_eq!(program.focus, Some(Focus::Link(1)));
        key(&mut program, KeyCode::Tab);
        assert_eq!(program.focus, Some(Focus::Link(2)));
        assert_eq!(program.focused_url(), Some("https://e/2"));
        key(&mut program, KeyCode::Enter);
        assert_eq!(
            recorded.lock().unwrap().last(),
            Some(&BrowserAction::FollowLink {
                link_id: 2,
                action_id: None
            })
        );
    }

    #[test]
    fn hint_mode_labels_visible_targets_and_follows_the_typed_one() {
        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('f'));
        let hints = program.hints.clone().expect("hint mode");
        assert_eq!(hints.hints.len(), 3);
        assert_eq!(hints.hints[1].label, "s");
        key(&mut program, KeyCode::Char('s'));
        assert!(program.hints.is_none());
        assert_eq!(
            recorded.lock().unwrap().last(),
            Some(&BrowserAction::FollowLink {
                link_id: 2,
                action_id: None
            })
        );
    }

    #[test]
    fn clicking_a_link_follows_it() {
        let (mut program, recorded) = program_with(3);
        let body = program.layout().body;
        // "paragraph 2 " is 12 columns; the link starts after it.
        let at = bmux_tui::geometry::Point::new(body.x + 13, body.y + 2);
        for kind in [
            bmux_tui::event::MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
            bmux_tui::event::MouseEventKind::Up(bmux_tui::event::MouseButton::Left),
        ] {
            program
                .update(RuntimeEvent::Terminal(bmux_tui::event::Event::Mouse(
                    bmux_tui::event::MouseEvent::new(kind, at),
                )))
                .unwrap();
        }
        assert_eq!(
            recorded.lock().unwrap().last(),
            Some(&BrowserAction::FollowLink {
                link_id: 2,
                action_id: None
            })
        );
    }

    #[test]
    fn hint_labels_never_prefix_each_other() {
        let labels = hint_labels(30);
        assert_eq!(labels.len(), 30);
        assert!(labels.iter().all(|label| label.len() == 2));
        let unique = labels.iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(unique.len(), 30);
    }

    #[test]
    fn search_jumps_to_matches_and_marks_them() {
        let (mut program, _) = program_with(30);
        key(&mut program, KeyCode::Char('/'));
        for ch in "paragraph 20".chars() {
            key(&mut program, KeyCode::Char(ch));
        }
        key(&mut program, KeyCode::Enter);
        assert!(
            program.status.starts_with("match 1 of"),
            "{}",
            program.status
        );
        let buffer = paint(&mut program);
        assert_eq!(
            row_text(&buffer, program.layout().body.y),
            "paragraph 20 link 20"
        );
    }

    #[test]
    fn a_search_jump_survives_the_scroll_sync_it_triggers() {
        let (mut program, _) = program_with(30);
        key(&mut program, KeyCode::Char('/'));
        for ch in "paragraph 20".chars() {
            key(&mut program, KeyCode::Char(ch));
        }
        key(&mut program, KeyCode::Enter);
        let generation = program.request_generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::ScrollSynced {
                page: Box::new(page(30)),
                generation,
            }))
            .unwrap();
        let buffer = paint(&mut program);
        assert_eq!(
            row_text(&buffer, program.layout().body.y),
            "paragraph 20 link 20"
        );
    }

    /// `page(paragraphs)` in a Chromium tab, whose links have ids of their own.
    fn cdp_page(ids: impl IntoIterator<Item = u32>) -> SemanticPage {
        let mut shown = page(0);
        for id in ids {
            let mut block = page(id).blocks.remove(id as usize - 1);
            if let BlockKind::Paragraph { runs } = &mut block.kind {
                let link = runs[1].link.as_mut().unwrap();
                link.action_id = Some(trowser_session_models::ActionId::new(format!("a-{id}")));
            }
            shown.blocks.push(block);
        }
        shown
    }

    fn cdp_tab() -> Vec<trowser_session_models::TabSummary> {
        vec![trowser_session_models::TabSummary {
            id: trowser_session_models::TabId::new("tab-0"),
            active: true,
            backend: Some(trowser_session_models::TabBackend::Cdp),
            ..trowser_session_models::TabSummary::default()
        }]
    }

    /// A program that shows `shown`, just loaded in Chromium; returns its load's generation.
    fn settling_program(shown: SemanticPage) -> (BrowserProgram, Recorded, u64) {
        let (mut program, recorded) = program_with(1);
        let generation = program.begin_request("opening URL");
        program
            .update(RuntimeEvent::Message(BrowserMessage::PageLoaded {
                page: Box::new(shown),
                tabs: cdp_tab(),
                generation,
            }))
            .unwrap();
        paint(&mut program);
        (program, recorded, generation)
    }

    fn settled(
        program: &mut BrowserProgram,
        page: SemanticPage,
        generation: u64,
        done: bool,
    ) -> Invalidation {
        let update = program
            .update(RuntimeEvent::Message(BrowserMessage::PageSettled {
                page: Box::new(page),
                tabs: cdp_tab(),
                generation,
                done,
            }))
            .unwrap();
        paint(program);
        update.invalidation
    }

    #[test]
    fn a_chromium_page_settles_while_it_is_shown() {
        let (mut program, recorded, generation) = settling_program(cdp_page(1..=3));
        let tab = trowser_session_models::TabId::new("tab-0");
        assert_eq!(
            *recorded.lock().unwrap(),
            [
                BrowserAction::Settle(tab.clone()),
                BrowserAction::LookAgain(tab.clone())
            ]
        );
        assert!(!program.loading, "the page is there");
        // Nothing new: nothing is drawn, and it is looked at again.
        recorded.lock().unwrap().clear();
        let drawn = settled(&mut program, cdp_page(1..=3), generation, false);
        assert_eq!(drawn, Invalidation::None);
        assert_eq!(*recorded.lock().unwrap(), [BrowserAction::LookAgain(tab)]);
        recorded.lock().unwrap().clear();
        let drawn = settled(&mut program, cdp_page(1..=4), generation, true);
        assert_eq!(drawn, Invalidation::Redraw);
        assert_eq!(program.page.blocks.len(), 4);
        assert!(recorded.lock().unwrap().is_empty());
        // What comes later is not for this page.
        settled(&mut program, cdp_page(1..=5), generation, false);
        assert_eq!(program.page.blocks.len(), 4);
    }

    /// Nothing asks for the frames of a native page outside visual mode: what its scripts make
    /// of it is read again there, too.
    #[test]
    fn a_native_page_settles_unless_it_is_shown_visually() {
        for (mode, settles) in [
            (RenderMode::Reader, true),
            (RenderMode::Page, true),
            (RenderMode::Visual, false),
        ] {
            let (mut program, recorded) = program_with(1);
            program.render_mode = mode;
            program.preferred_mode = mode;
            let generation = program.begin_request("opening URL");
            let mut tabs = cdp_tab();
            tabs[0].backend = Some(trowser_session_models::TabBackend::Native);
            program
                .update(RuntimeEvent::Message(BrowserMessage::PageLoaded {
                    page: Box::new(page(2)),
                    tabs,
                    generation,
                }))
                .unwrap();
            let settle = BrowserAction::Settle(trowser_session_models::TabId::new("tab-0"));
            let asked = recorded.lock().unwrap().contains(&settle);
            assert_eq!(asked, settles, "{mode:?}");
        }
    }

    #[test]
    fn a_settled_page_leaves_view_focus_and_typed_text_in_place() {
        let (mut program, _, generation) = settling_program(cdp_page(10..=40));
        for _ in 0..12 {
            key(&mut program, KeyCode::Char('j'));
            paint(&mut program);
        }
        key(&mut program, KeyCode::Tab);
        let Some(Focus::Link(number)) = program.focus else {
            panic!("a link has the focus");
        };
        let link =
            |program: &BrowserProgram, number| program.document.link(number).unwrap().url.clone();
        let focused = link(&program, number);
        let before = row_text(&paint(&mut program), program.layout().body.y);
        assert!(before.starts_with("paragraph"), "{before}");
        program.open_prompt(
            super::PromptState::ControlInput {
                control_id: 1,
                action_id: None,
            },
            "typed",
        );
        // Five paragraphs before all others: every link has another number.
        settled(&mut program, cdp_page(5..=45), generation, true);
        assert_eq!(program.page.blocks.len(), 41);
        let after = row_text(&paint(&mut program), program.layout().body.y);
        assert_eq!(before, after);
        assert_eq!(program.focus, Some(Focus::Link(number + 5)));
        assert_eq!(link(&program, number + 5), focused);
        assert_eq!(program.prompt_text(), "typed");
    }

    #[test]
    fn a_settled_page_waits_for_link_hints_and_yields_to_another_page() {
        let (mut program, _, generation) = settling_program(cdp_page(1..=3));
        key(&mut program, KeyCode::Char('f'));
        assert!(program.hints.is_some());
        settled(&mut program, cdp_page(1..=4), generation, true);
        assert_eq!(program.page.blocks.len(), 3, "its labels are on screen");
        key(&mut program, KeyCode::Escape);
        assert_eq!(program.page.blocks.len(), 4);
        // A page its script went to is shown from its top.
        let (mut program, _, generation) = settling_program(cdp_page(1..=30));
        for _ in 0..9 {
            key(&mut program, KeyCode::Char('j'));
            paint(&mut program);
        }
        let mut other = cdp_page(31..=60);
        other.url = "https://example.com/other".to_string();
        settled(&mut program, other, generation, false);
        let top = row_text(&paint(&mut program), program.layout().body.y);
        assert!(top.starts_with("paragraph 31"), "{top}");
        // One that is on its way leaves nothing of this one to settle.
        program.action(BrowserAction::Reload);
        settled(&mut program, cdp_page(1..=2), generation, true);
        assert_eq!(program.page.blocks.len(), 30);
    }

    #[test]
    fn scroll_sync_keeps_the_view_on_the_same_block() {
        let (mut program, _) = program_with(30);
        for _ in 0..10 {
            key(&mut program, KeyCode::Char('j'));
            paint(&mut program);
        }
        let before = row_text(&paint(&mut program), program.layout().body.y);
        let generation = program.request_generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::ScrollSynced {
                page: Box::new(page(30)),
                generation,
            }))
            .unwrap();
        let after = row_text(&paint(&mut program), program.layout().body.y);
        assert_eq!(before, after);
    }

    #[test]
    fn quits_on_q_and_ctrl_c() {
        let (mut program, _) = program_with(1);
        assert_eq!(
            key(&mut program, KeyCode::Char('q')).lifecycle,
            Lifecycle::Exit
        );
        let ctrl_c = KeyStroke {
            key: KeyCode::Char('c'),
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        };
        let update = program
            .update(RuntimeEvent::Terminal(bmux_tui::event::Event::Key(ctrl_c)))
            .unwrap();
        assert_eq!(update.lifecycle, Lifecycle::Exit);
    }

    fn visual_snapshot(rows: u32) -> bmux_html_models::LayoutSnapshot {
        use bmux_html_models::{
            Band, CellPoint, CellRect, FocusRole, Focusable, LayoutSnapshot, NodeId, TextCluster,
            TextRun, TextRunKind, TextStyle,
        };
        let run = |row: u32, text: &str| TextRun {
            node: NodeId(u64::from(row) + 10),
            context: NodeId(u64::from(row) + 10),
            origin: CellPoint::new(0, row),
            text: text.to_string(),
            clusters: (0..text.len())
                .map(|offset| TextCluster {
                    offset: u32::try_from(offset).unwrap(),
                    width: 1,
                    text: u32::try_from(offset).unwrap()..u32::try_from(offset + 1).unwrap(),
                })
                .collect(),
            source: 0..u32::try_from(text.len()).unwrap(),
            style: TextStyle::default(),
            background: None,
            link: None,
            kind: TextRunKind::Content,
            clip: None,
        };
        let runs = (0..rows)
            .map(|row| run(row, &format!("visual row {row}")))
            .collect::<Vec<_>>();
        LayoutSnapshot {
            cols: 40,
            rows,
            bands: vec![Band {
                rows: 0..rows,
                runs: (0..rows).collect(),
                signature: 1,
                ..Band::default()
            }],
            runs,
            focusables: vec![Focusable {
                node: NodeId(99),
                rect: CellRect::new(0, 2, 10, 1),
                role: FocusRole::Input,
                tab_index: 0,
            }],
            ..LayoutSnapshot::default()
        }
    }

    fn last_visual(recorded: &Recorded) -> Option<crate::visual::VisualRequest> {
        recorded
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|action| match action {
                BrowserAction::Visual { request, .. } => Some(request.clone()),
                _ => None,
            })
    }

    fn load_visual(
        program: &mut BrowserProgram,
        snapshot: bmux_html_models::LayoutSnapshot,
        frame: u64,
    ) {
        load_visual_with(program, snapshot, frame, Vec::new());
    }

    fn load_visual_with(
        program: &mut BrowserProgram,
        snapshot: bmux_html_models::LayoutSnapshot,
        frame: u64,
        matches: Vec<crate::visual::PageMatch>,
    ) {
        load_visual_full(program, snapshot, frame, matches, None);
    }

    fn load_visual_full(
        program: &mut BrowserProgram,
        snapshot: bmux_html_models::LayoutSnapshot,
        frame: u64,
        matches: Vec<crate::visual::PageMatch>,
        wake: Option<std::time::Duration>,
    ) {
        load_visual_frame(program, snapshot, frame, matches, wake, Vec::new());
    }

    fn load_visual_frame(
        program: &mut BrowserProgram,
        snapshot: bmux_html_models::LayoutSnapshot,
        frame: u64,
        matches: Vec<crate::visual::PageMatch>,
        wake: Option<std::time::Duration>,
        rasters: Vec<crate::visual::IslandPixels>,
    ) {
        load_visual_frame_full(program, snapshot, frame, matches, wake, rasters, None);
    }

    fn load_visual_frame_with_scroll(
        program: &mut BrowserProgram,
        snapshot: bmux_html_models::LayoutSnapshot,
        frame: u64,
        unconsumed: bmux_html_models::ScrollRequest,
    ) {
        load_visual_frame_full(
            program,
            snapshot,
            frame,
            Vec::new(),
            None,
            Vec::new(),
            Some(unconsumed),
        );
    }

    fn load_visual_frame_full(
        program: &mut BrowserProgram,
        snapshot: bmux_html_models::LayoutSnapshot,
        frame: u64,
        matches: Vec<crate::visual::PageMatch>,
        wake: Option<std::time::Duration>,
        rasters: Vec<crate::visual::IslandPixels>,
        unconsumed_scroll: Option<bmux_html_models::ScrollRequest>,
    ) {
        load_visual_focused(
            program,
            snapshot,
            frame,
            (matches, wake, rasters, unconsumed_scroll),
            None,
        );
    }

    type Extras = (
        Vec<crate::visual::PageMatch>,
        Option<std::time::Duration>,
        Vec<crate::visual::IslandPixels>,
        Option<bmux_html_models::ScrollRequest>,
    );

    fn load_visual_focused(
        program: &mut BrowserProgram,
        snapshot: bmux_html_models::LayoutSnapshot,
        frame: u64,
        (matches, wake, rasters, unconsumed_scroll): Extras,
        focus: Option<bmux_html_models::NodeId>,
    ) {
        let generation = program.sync.generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::VisualLoaded {
                loaded: Box::new(crate::visual::VisualLoaded {
                    tab: trowser_session_models::TabId::new("tab-0"),
                    base: crate::visual::VisualBase {
                        frame,
                        snapshot: std::sync::Arc::new(snapshot),
                    },
                    shift: None,
                    url: "file:///page.html".to_string(),
                    title: "Visual".to_string(),
                    focus,
                    navigated: false,
                    notice: None,
                    reveal: None,
                    unconsumed_scroll,
                    matches,
                    wake,
                    rasters,
                    tabs: Vec::new(),
                }),
                generation,
            }))
            .unwrap();
    }

    /// Launched with a URL on a profile with saved tabs: until the URL's page
    /// arrives the daemon's active tab is a restored one, so no layout is
    /// asked for (a resize meanwhile would otherwise show the restored page).
    #[test]
    fn a_page_still_opening_is_not_replaced_by_the_restored_tabs_layout() {
        use crate::visual::VisualRequest;

        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        assert_eq!(program.render_mode, crate::RenderMode::Visual);
        load_visual(&mut program, visual_snapshot(10), 1);

        program
            .update(RuntimeEvent::Message(BrowserMessage::StartAction(
                BrowserAction::OpenUrl("file:///opened.html".to_string()),
            )))
            .unwrap();
        program
            .update(RuntimeEvent::Terminal(bmux_tui::event::Event::Resize(
                Size::new(50, 14),
            )))
            .unwrap();
        assert!(matches!(
            recorded.lock().unwrap().last(),
            Some(BrowserAction::OpenUrl(url)) if url == "file:///opened.html"
        ));

        let generation = program.request_generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::PageLoaded {
                page: Box::new(page(2)),
                tabs: vec![trowser_session_models::TabSummary {
                    id: trowser_session_models::TabId::new("tab-2"),
                    url: "file:///opened.html".to_string(),
                    title: "Opened".to_string(),
                    active: true,
                    sleeping: false,
                    backend: None,
                    backend_fallback: false,
                    history: None,
                }],
                generation,
            }))
            .unwrap();
        assert!(matches!(
            recorded.lock().unwrap().last(),
            Some(BrowserAction::Visual {
                request: VisualRequest::Snapshot,
                ..
            })
        ));
    }

    #[test]
    fn visual_mode_paints_the_layout_and_routes_input_to_the_document() {
        use crate::visual::VisualRequest;
        use bmux_html_models::{CellPoint, InputEvent, NodeId};

        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        assert_eq!(program.render_mode, crate::RenderMode::Visual);
        assert_eq!(last_visual(&recorded), Some(VisualRequest::Snapshot));

        load_visual(&mut program, visual_snapshot(40), 1);
        let buffer = paint(&mut program);
        let body = program.layout().body;
        assert_eq!(row_text(&buffer, body.y), "visual row 0");

        // Scrolling is local. The page hears of it, which the view does not wait for: one request
        // at a time, the next with where the view is by then.
        let before = recorded.lock().unwrap().len();
        for row in 1..4 {
            key(&mut program, KeyCode::Char('j'));
            let buffer = paint(&mut program);
            assert_eq!(row_text(&buffer, body.y), format!("visual row {row}"));
            assert_eq!(recorded.lock().unwrap().len(), before + 1);
        }
        assert_eq!(last_visual(&recorded), Some(VisualRequest::Snapshot));
        for generation in 2..4 {
            load_visual(&mut program, visual_snapshot(40), generation);
            assert_eq!(recorded.lock().unwrap().len(), before + 2);
        }
        key(&mut program, KeyCode::Char('k'));
        key(&mut program, KeyCode::Char('k'));
        for generation in 4..6 {
            load_visual(&mut program, visual_snapshot(40), generation);
        }

        // Tab asks the document for the next focus target (it may be anywhere
        // on the page); once focus lands on the text field, keys type into it,
        // queued in order behind the request in flight.
        key(&mut program, KeyCode::Tab);
        assert_eq!(
            last_visual(&recorded),
            Some(VisualRequest::Input(vec![InputEvent::FocusStep {
                backwards: false
            }]))
        );
        load_visual_focused(
            &mut program,
            visual_snapshot(40),
            2,
            (Vec::new(), None, Vec::new(), None),
            Some(NodeId(99)),
        );
        key(&mut program, KeyCode::Char('h'));
        key(&mut program, KeyCode::Char('i'));
        assert!(
            matches!(last_visual(&recorded), Some(VisualRequest::Input(events)) if matches!(&events[0], InputEvent::Key { key, .. } if key == "h"))
        );
        load_visual_focused(
            &mut program,
            visual_snapshot(40),
            3,
            (Vec::new(), None, Vec::new(), None),
            Some(NodeId(99)),
        );
        let Some(VisualRequest::Input(events)) = last_visual(&recorded) else {
            panic!("typed keys were not sent");
        };
        assert!(matches!(&events[0], InputEvent::Key { key, .. } if key == "i"));
        load_visual(&mut program, visual_snapshot(40), 4);

        // Escape stops typing, and the page gets it too; a click goes to the document cell
        // under it.
        key(&mut program, KeyCode::Escape);
        assert!(
            matches!(last_visual(&recorded), Some(VisualRequest::Input(events)) if matches!(&events[0], InputEvent::Key { key, .. } if key == "Escape"))
        );
        load_visual(&mut program, visual_snapshot(40), 5);
        let click = bmux_tui::event::MouseEvent {
            kind: bmux_tui::event::MouseEventKind::Up(bmux_tui::event::MouseButton::Left),
            position: bmux_tui::geometry::Point::new(3, body.y + 1),
            modifiers: bmux_tui::event::MouseModifiers::default(),
        };
        program
            .update(RuntimeEvent::Terminal(bmux_tui::event::Event::Mouse(click)))
            .unwrap();
        assert!(matches!(
            last_visual(&recorded),
            Some(VisualRequest::Input(events))
                if events == vec![InputEvent::Click { point: CellPoint::new(3, 2) }]
        ));
    }

    #[test]
    fn visual_mode_falls_back_to_reader_when_the_tab_cannot_be_shown() {
        let (mut program, _recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        let generation = program.sync.generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::VisualFailed {
                message: "visual mode needs a tab on the native backend".to_string(),
                generation,
            }))
            .unwrap();
        assert_eq!(program.render_mode, crate::RenderMode::Reader);
        assert!(program.status.contains("native backend"));
    }

    #[test]
    fn the_body_starts_under_the_chrome_whatever_the_tab_count() {
        use crate::visual::VisualRequest;
        use bmux_html_models::{CellPoint, InputEvent};

        let (mut program, recorded) = program_with(3);
        let body_y = program.layout().body.y;
        assert_eq!(body_y, 3, "tab strip, toolbar and edge rows");
        for count in [0, 1, 2, 9] {
            program.set_tabs(vec![trowser_session_models::TabSummary::default(); count]);
            assert_eq!(program.layout().body.y, body_y);
        }
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        load_visual(&mut program, visual_snapshot(40), 1);
        let buffer = paint(&mut program);
        assert_eq!(row_text(&buffer, body_y), "visual row 0");
        let click = bmux_tui::event::MouseEvent {
            kind: bmux_tui::event::MouseEventKind::Up(bmux_tui::event::MouseButton::Left),
            position: bmux_tui::geometry::Point::new(3, body_y),
            modifiers: bmux_tui::event::MouseModifiers::default(),
        };
        program
            .update(RuntimeEvent::Terminal(bmux_tui::event::Event::Mouse(click)))
            .unwrap();
        assert!(matches!(
            last_visual(&recorded),
            Some(VisualRequest::Input(events))
                if events == vec![InputEvent::Click { point: CellPoint::new(3, 0) }]
        ));
    }

    #[test]
    fn pages_with_scroll_panes_scroll_through_the_document() {
        use crate::visual::VisualRequest;
        use bmux_html_models::{
            CellPoint, CellRect, InputEvent, NodeId, ScrollContainer, ScrollGranularity,
            ScrollRequest,
        };

        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        // A page whose content scrolls inside a pane of its own, like a docs
        // site whose html and body fill the viewport.
        let mut snapshot = visual_snapshot(10);
        snapshot.scroll_containers.push(ScrollContainer {
            node: NodeId(7),
            rect: CellRect::new(0, 0, 30, 8),
            clip: None,
            offset: CellPoint::new(0, 0),
            extent: CellPoint::new(30, 80),
            scrolls_x: false,
            scrolls_y: true,
        });
        load_visual(&mut program, snapshot.clone(), 1);
        key(&mut program, KeyCode::Char('j'));
        assert_eq!(
            last_visual(&recorded),
            Some(VisualRequest::Input(vec![InputEvent::Scroll {
                point: None,
                delta_cols: 0,
                delta_rows: 1,
                granularity: ScrollGranularity::Line,
            }]))
        );
        load_visual(&mut program, snapshot.clone(), 2);
        key(&mut program, KeyCode::Char('G'));
        assert!(matches!(
            last_visual(&recorded),
            Some(VisualRequest::Input(events)) if matches!(
                events.as_slice(),
                [InputEvent::Scroll { delta_rows: 1, granularity: ScrollGranularity::Document, .. }]
            )
        ));

        // Scrolling the panes can't take moves this view of the page.
        let mut long = visual_snapshot(40);
        long.scroll_containers = snapshot.scroll_containers.clone();
        load_visual_frame_with_scroll(
            &mut program,
            long,
            3,
            ScrollRequest {
                delta_cols: 0,
                delta_rows: 2,
                granularity: ScrollGranularity::Line,
            },
        );
        let buffer = paint(&mut program);
        // The pane's scrollbar sits in its last column.
        assert!(row_text(&buffer, program.layout().body.y).starts_with("visual row 2 "));
    }

    #[test]
    fn g_and_shift_g_go_to_the_main_panes_ends_and_panes_get_scrollbars() {
        use crate::visual::VisualRequest;
        use bmux_html_models::{
            CellPoint, CellRect, InputEvent, NodeId, ScrollContainer, ScrollGranularity,
        };

        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        // A sidebar (columns 0 to 9) and a wider main pane (10 to 37).
        let pane = |node, col, width| ScrollContainer {
            node: NodeId(node),
            rect: CellRect::new(col, 1, width, 7),
            clip: None,
            offset: CellPoint::new(0, 0),
            extent: CellPoint::new(width, 60),
            scrolls_x: false,
            scrolls_y: true,
        };
        let mut snapshot = visual_snapshot(8);
        snapshot.scroll_containers = vec![pane(7, 0, 10), pane(8, 10, 28)];
        load_visual(&mut program, snapshot.clone(), 1);
        for (code, rows) in [(KeyCode::Char('G'), 1), (KeyCode::Char('g'), -1)] {
            key(&mut program, code);
            assert_eq!(
                last_visual(&recorded),
                Some(VisualRequest::Input(vec![InputEvent::Scroll {
                    point: Some(CellPoint::new(24, 4)),
                    delta_cols: 0,
                    delta_rows: rows,
                    granularity: ScrollGranularity::Document,
                }]))
            );
            load_visual(&mut program, snapshot.clone(), 2);
        }
        // Each pane that overflows shows a scrollbar in its last column.
        let buffer = paint(&mut program);
        let body = program.layout().body;
        let cell = |x: u16, y: u16| {
            buffer
                .get(bmux_tui::geometry::Point::new(x, y))
                .unwrap()
                .symbol
                .as_str()
                .to_string()
        };
        for column in [9, 37] {
            assert!(
                (body.y + 1..body.y + 8).any(|y| cell(column, y) != " "
                    && !cell(column, y).chars().all(char::is_alphanumeric)),
                "no scrollbar in column {column}"
            );
        }
    }

    #[test]
    fn pages_open_visually_by_default_and_return_after_a_fallback() {
        let mut program = BrowserProgram::new(page(3), Size::new(40, 12));
        assert_eq!(program.render_mode, crate::RenderMode::Visual);
        let generation = program.sync.generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::VisualFailed {
                message: "visual mode needs a tab on the native backend".to_string(),
                generation,
            }))
            .unwrap();
        assert_eq!(program.render_mode, crate::RenderMode::Reader);
        // The next page is tried visually again.
        let generation = program.request_generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::PageLoaded {
                page: Box::new(page(2)),
                tabs: Vec::new(),
                generation,
            }))
            .unwrap();
        assert_eq!(program.render_mode, crate::RenderMode::Visual);
        // Choosing a mode with `m` makes it the preference.
        key(&mut program, KeyCode::Char('m'));
        assert_eq!(program.render_mode, crate::RenderMode::Reader);
        let generation = program.request_generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::PageLoaded {
                page: Box::new(page(2)),
                tabs: Vec::new(),
                generation,
            }))
            .unwrap();
        assert_eq!(program.render_mode, crate::RenderMode::Reader);
    }

    #[test]
    fn visual_search_uses_the_engines_matches() {
        use bmux_html_models::CellRect;
        use bmux_tui::style::Color;

        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        load_visual(&mut program, visual_snapshot(40), 1);

        key(&mut program, KeyCode::Char('/'));
        for ch in "Row 1".chars() {
            key(&mut program, KeyCode::Char(ch));
        }
        key(&mut program, KeyCode::Enter);
        // The page is searched as the query is typed: the first request
        // (for "r") is still out, so the full query follows its answer.
        load_visual(&mut program, visual_snapshot(40), 2);
        let find = recorded
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|action| match action {
                BrowserAction::Visual { find, .. } => Some(find.clone()),
                _ => None,
            });
        assert_eq!(find, Some(Some("row 1".to_string())));

        // "visual row 1", "visual row 10", ... as the daemon finds them.
        let matches = [1, 10, 11, 12]
            .into_iter()
            .map(|row| crate::visual::PageMatch {
                rects: vec![CellRect::new(7, row, 5, 1)],
                key: crate::visual::MatchKey {
                    context: bmux_html_models::NodeId(u64::from(row)),
                    source: 8..13,
                },
                hidden: false,
            })
            .collect();
        load_visual_with(&mut program, visual_snapshot(40), 3, matches);
        assert_eq!(program.status, "match 1 of 4: row 1");
        assert_eq!(program.search_position, Some((Some(0), 4)));
        // Escape leaves the find bar; the matches stay for n and N.
        key(&mut program, KeyCode::Escape);
        assert!(!program.find.open);
        let body = program.layout().body;
        let buffer = paint(&mut program);
        let bg = |buffer: &Buffer, x: u16, y: u16| {
            buffer
                .get(bmux_tui::geometry::Point::new(x, y))
                .unwrap()
                .style
                .bg
        };
        assert_eq!(bg(&buffer, 7, body.y + 1), Some(Color::Yellow));
        assert_eq!(bg(&buffer, 6, body.y + 1), None);

        // n selects the next match and scrolls it into view; the scrollbar
        // in the last column marks match rows.
        key(&mut program, KeyCode::Char('n'));
        assert_eq!(program.status, "match 2 of 4: row 1");
        let buffer = paint(&mut program);
        let top = program.visual.as_ref().unwrap().state.scroll_row;
        assert!(top <= 10 && 10 < top + u32::from(body.height), "top {top}");
        let row = body.y + u16::try_from(10 - top).unwrap();
        assert_eq!(bg(&buffer, 7, row), Some(Color::Yellow));
        let gutter = body.right() - 1;
        assert!(
            (body.y..body.bottom()).any(|y| bg(&buffer, gutter, y) == Some(Color::Magenta)),
            "no scrollbar marks"
        );
        key(&mut program, KeyCode::Char('N'));
        assert_eq!(program.status, "match 1 of 4: row 1");

        // Escape clears the search.
        key(&mut program, KeyCode::Escape);
        assert_eq!(program.visual.as_ref().unwrap().matches, Vec::new());
    }

    #[test]
    fn print_preview_shows_the_pages_and_esc_leaves_it() {
        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('p'));
        let asked = recorded
            .lock()
            .unwrap()
            .iter()
            .any(|action| matches!(action, BrowserAction::PrintPreview { .. }));
        assert!(asked, "p asks for the print layout");
        let generation = program.request_generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::PrintPreview {
                pages: vec![visual_snapshot(3), visual_snapshot(2)],
                generation,
            }))
            .unwrap();
        let preview = program.preview.as_ref().expect("the preview shows");
        // Two pages stacked with a one-row gap.
        assert_eq!(preview.snapshot().rows, 3 + 1 + 2);
        assert_eq!(preview.snapshot().runs.len(), 5);
        assert!(program.status.contains("2 pages"), "{}", program.status);
        let buffer = paint(&mut program);
        let body = program.layout().body;
        let row: String = (body.x..body.right())
            .filter_map(|x| buffer.get(bmux_tui::geometry::Point::new(x, body.y)))
            .map(|cell| cell.symbol.to_string())
            .collect();
        assert!(row.contains("visual row 0"), "{row:?}");
        key(&mut program, KeyCode::Escape);
        assert!(program.preview.is_none());
    }

    #[test]
    fn a_match_hidden_in_a_scroll_pane_asks_the_daemon_to_reveal_it() {
        use bmux_html_models::{CellRect, NodeId};

        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        load_visual(&mut program, visual_snapshot(40), 1);
        key(&mut program, KeyCode::Char('/'));
        key(&mut program, KeyCode::Char('x'));
        key(&mut program, KeyCode::Enter);
        let found = |row: u32, hidden: bool| crate::visual::PageMatch {
            rects: vec![CellRect::new(2, row, 1, 1)],
            key: crate::visual::MatchKey {
                context: NodeId(u64::from(row)),
                source: 0..1,
            },
            hidden,
        };
        // The second match is inside a pane that has scrolled it away.
        load_visual_with(
            &mut program,
            visual_snapshot(40),
            2,
            vec![found(1, false), found(3, true)],
        );
        assert_eq!(program.search_position, Some((Some(0), 2)));
        key(&mut program, KeyCode::Escape);
        key(&mut program, KeyCode::Char('n'));
        assert_eq!(program.search_position, Some((Some(1), 2)));
        // Behind the request in flight (the query's refresh), then sent.
        assert!(program.sync.pending_reveal.is_some());
        load_visual_with(
            &mut program,
            visual_snapshot(40),
            3,
            vec![found(1, false), found(3, true)],
        );
        assert_eq!(
            last_visual(&recorded),
            Some(crate::visual::VisualRequest::RevealMatch(
                crate::visual::MatchKey {
                    context: NodeId(3),
                    source: 0..1,
                }
            ))
        );
        // The daemon scrolled the pane: the match shows, and the view follows it.
        load_visual_with(
            &mut program,
            visual_snapshot(40),
            4,
            vec![found(1, false), found(3, false)],
        );
        assert_eq!(program.search_position, Some((Some(1), 2)));
        assert_eq!(program.visual.as_ref().unwrap().current_match, Some(1));
        assert!(
            program
                .visual
                .as_ref()
                .unwrap()
                .hidden_selection()
                .is_none()
        );
    }

    #[test]
    fn visual_hints_label_links_and_focus_targets_in_view() {
        use crate::visual::VisualRequest;
        use bmux_html_models::{CellRect, InputEvent, LinkRegion, NodeId};

        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        let mut snapshot = visual_snapshot(40);
        snapshot.links = vec![
            LinkRegion {
                node: NodeId(50),
                href: "https://example.com/next".into(),
                rects: vec![CellRect::new(3, 4, 6, 1)],
            },
            // Below the view: no label.
            LinkRegion {
                node: NodeId(51),
                href: "https://example.com/far".into(),
                rects: vec![CellRect::new(0, 30, 6, 1)],
            },
        ];
        load_visual(&mut program, snapshot, 1);
        key(&mut program, KeyCode::Char('f'));
        let hints = program.hints.clone().expect("hint mode");
        let body = program.layout().body;
        assert_eq!(
            hints
                .hints
                .iter()
                .map(|hint| (hint.label.as_str(), hint.target, hint.at))
                .collect::<Vec<_>>(),
            [
                (
                    "a",
                    super::HintTarget::Visual(NodeId(99)),
                    bmux_tui::geometry::Point::new(body.x, body.y + 2)
                ),
                (
                    "s",
                    super::HintTarget::Visual(NodeId(50)),
                    bmux_tui::geometry::Point::new(body.x + 3, body.y + 4)
                ),
            ]
        );
        key(&mut program, KeyCode::Char('s'));
        assert!(program.hints.is_none());
        assert_eq!(program.status, "https://example.com/next");
        assert_eq!(
            last_visual(&recorded),
            Some(VisualRequest::Input(vec![
                InputEvent::Focus {
                    node: Some(NodeId(50))
                },
                InputEvent::Activate { node: NodeId(50) },
            ]))
        );

        // A text field takes keys after its hint.
        load_visual(&mut program, visual_snapshot(40), 2);
        key(&mut program, KeyCode::Char('f'));
        key(&mut program, KeyCode::Char('a'));
        assert!(program.visual.as_ref().unwrap().typing);
    }

    #[test]
    fn visual_pages_with_timers_poll_for_frames() {
        use crate::visual::VisualRequest;

        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        load_visual_full(
            &mut program,
            visual_snapshot(40),
            1,
            Vec::new(),
            Some(std::time::Duration::from_millis(100)),
        );
        assert_eq!(
            recorded.lock().unwrap().last(),
            Some(&BrowserAction::VisualWait {
                tab: trowser_session_models::TabId::new("tab-0"),
                frame: 1,
                wake: std::time::Duration::from_millis(100),
            })
        );
        let before = recorded.lock().unwrap().len();
        // A stale tick (a newer request was sent since) does nothing.
        let stale = program.sync.generation.wrapping_sub(1);
        program
            .update(RuntimeEvent::Message(BrowserMessage::VisualTick {
                generation: stale,
            }))
            .unwrap();
        assert_eq!(recorded.lock().unwrap().len(), before);
        let generation = program.sync.generation;
        program
            .update(RuntimeEvent::Message(BrowserMessage::VisualTick {
                generation,
            }))
            .unwrap();
        assert_eq!(recorded.lock().unwrap().len(), before + 1);
        assert_eq!(last_visual(&recorded), Some(VisualRequest::Snapshot));
        // Input does not wait for the daemon to say something.
        load_visual_full(
            &mut program,
            visual_snapshot(40),
            2,
            Vec::new(),
            Some(std::time::Duration::from_millis(100)),
        );
        assert!(matches!(
            recorded.lock().unwrap().last(),
            Some(BrowserAction::VisualWait { frame: 2, .. })
        ));
        key(&mut program, KeyCode::Tab);
        assert!(matches!(
            last_visual(&recorded),
            Some(VisualRequest::Input(_))
        ));
        // Leaving visual mode stops polling and refreshes the reader view.
        load_visual(&mut program, visual_snapshot(40), 2);
        key(&mut program, KeyCode::Char('m'));
        assert_eq!(
            recorded.lock().unwrap().last(),
            Some(&BrowserAction::LoadActiveSnapshot)
        );
        let generation = program.sync.generation;
        let count = recorded.lock().unwrap().len();
        program
            .update(RuntimeEvent::Message(BrowserMessage::VisualTick {
                generation,
            }))
            .unwrap();
        assert_eq!(recorded.lock().unwrap().len(), count);
    }

    fn island_snapshot() -> bmux_html_models::LayoutSnapshot {
        use bmux_html_models::{
            Band, CellRect, IslandId, IslandKind, IslandSource, NodeId, RasterIsland,
        };
        let mut snapshot = visual_snapshot(40);
        snapshot.islands = vec![RasterIsland {
            id: IslandId(7),
            node: NodeId(70),
            rect: CellRect::new(2, 1, 16, 3),
            kind: IslandKind::Image,
            alt: Some("Red square".to_string()),
            caption: None,
            intrinsic: None,
            source: IslandSource::Lazy,
            link: None,
            clip: None,
        }];
        snapshot.bands = vec![Band {
            islands: vec![0],
            ..snapshot.bands[0].clone()
        }];
        snapshot
    }

    /// The images the last visual request asked for.
    fn last_images(recorded: &Recorded) -> Option<crate::visual::RasterWant> {
        recorded
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|action| match action {
                BrowserAction::Visual { images, .. } => Some(images.clone()),
                _ => None,
            })
            .expect("a visual request")
    }

    #[test]
    fn visual_islands_get_pixels_once_and_fall_back_to_text() {
        use bmux_html_models::{IslandId, PixelSize, RasterImage};

        // With graphics: islands in view are asked for, pixels kept by hash.
        let (mut program, recorded) = program_with(3);
        program.graphics = true;
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        load_visual(&mut program, island_snapshot(), 1);
        assert_eq!(
            last_images(&recorded),
            Some(crate::visual::RasterWant {
                want: vec![IslandId(7)],
                held: Vec::new(),
            })
        );
        let red = RasterImage {
            size: PixelSize::new(1, 1),
            rgba: vec![255, 0, 0, 255].into(),
        };
        let pixels = |pixels| {
            vec![crate::visual::IslandPixels {
                island: IslandId(7),
                hash: 42,
                pixels,
            }]
        };
        load_visual_frame(
            &mut program,
            island_snapshot(),
            2,
            Vec::new(),
            None,
            pixels(Some(red.clone())),
        );
        let visual = program.visual.as_ref().unwrap();
        assert_eq!(visual.rasters.get(&IslandId(7)), Some(&red));
        // The view places the pixels as a terminal image.
        let size = program.terminal_size;
        let mut buffer = Buffer::empty(Rect::new(0, 0, size.width, size.height));
        let mut frame = Frame::new(&mut buffer);
        {
            let mut cx = PaintCx::new(&mut frame);
            program.paint_document(&mut cx, program.layout().body);
        }
        assert!(
            frame.images().iter().any(|image| matches!(
                image,
                bmux_tui::image::ImageContribution::Present(placement)
                    if placement.key.as_str() == "visual:island:7"
            )),
            "{:?}",
            frame.images()
        );
        drop(frame);
        // The next request says the pixels are held; a frame naming the same
        // hash without pixels keeps them.
        key(&mut program, KeyCode::Char('j'));
        key(&mut program, KeyCode::Char('/'));
        key(&mut program, KeyCode::Char('x'));
        key(&mut program, KeyCode::Enter);
        assert!(matches!(
            last_images(&recorded),
            Some(crate::visual::RasterWant { held, .. }) if held == vec![42]
        ));
        load_visual_frame(
            &mut program,
            island_snapshot(),
            3,
            Vec::new(),
            None,
            pixels(None),
        );
        assert_eq!(
            program.visual.as_ref().unwrap().rasters.get(&IslandId(7)),
            Some(&red)
        );

        // Without graphics: nothing is asked for and the alt text shows.
        let (mut program, recorded) = program_with(3);
        key(&mut program, KeyCode::Char('m'));
        key(&mut program, KeyCode::Char('m'));
        load_visual(&mut program, island_snapshot(), 1);
        assert_eq!(last_images(&recorded), None);
        let buffer = paint(&mut program);
        let body = program.layout().body;
        let text = (body.y..body.bottom())
            .map(|y| row_text(&buffer, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("[Red square]"), "{text}");
    }
}
