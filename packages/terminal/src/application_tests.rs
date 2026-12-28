use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind, MouseModifiers};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui_components::toast_stack::ToastSeverity;
use bmux_tui_runtime::{Invalidation, Program, RuntimeEvent, SubscriptionKey, Update};
use trowser_render::{Block, BlockId, BlockKind, SemanticPage, TextRun};
use trowser_session_models::{TabBackend, TabHistory, TabId, TabSummary};

use super::BrowserApplicationRenderer;
use crate::RenderMode;
use crate::layout::{ChromeTarget, ModeControl};
use crate::runtime::{BrowserAction, BrowserMessage, BrowserProgram, Overlay};

type Recorded = Arc<Mutex<Vec<BrowserAction>>>;

const SIZES: [(u16, u16); 4] = [(160, 50), (100, 30), (80, 24), (60, 20)];

fn page() -> SemanticPage {
    SemanticPage {
        url: "https://example.com/docs/intro?lang=en".to_string(),
        title: "Docs".to_string(),
        blocks: (1..=12)
            .map(|id| {
                Block::new(
                    BlockId(id),
                    BlockKind::Paragraph {
                        runs: vec![
                            TextRun::plain(format!("Read part {id} ")),
                            TextRun::link("more", format!("https://example.com/{id}")),
                        ],
                    },
                )
            })
            .collect(),
        ..SemanticPage::default()
    }
}

fn tabs() -> Vec<TabSummary> {
    vec![
        TabSummary {
            id: TabId::new("tab-1"),
            url: "https://example.com/docs/intro?lang=en".to_string(),
            title: "Docs".to_string(),
            active: true,
            backend: Some(TabBackend::Native),
            history: Some(TabHistory {
                back: true,
                forward: false,
            }),
            ..TabSummary::default()
        },
        TabSummary {
            id: TabId::new("tab-2"),
            url: "https://rust-lang.org/".to_string(),
            title: "Rust\nProgramming\u{1b}[31m Language".to_string(),
            ..TabSummary::default()
        },
        TabSummary {
            id: TabId::new("tab-3"),
            url: "file:///tmp/notes.html".to_string(),
            sleeping: true,
            ..TabSummary::default()
        },
    ]
}

fn program(width: u16, height: u16) -> (BrowserProgram, Recorded) {
    let mut program = BrowserProgram::new(page(), Size::new(width, height));
    program.set_render_mode_preference(RenderMode::Reader);
    program.set_tabs(tabs());
    let recorded = Recorded::default();
    let sink = Arc::clone(&recorded);
    program.set_effect(Arc::new(move |action, _, _| {
        sink.lock().unwrap().push(action);
        bmux_tui_runtime::Command::concurrent(async { None })
    }));
    render(&mut program);
    (program, recorded)
}

fn render(program: &mut BrowserProgram) -> Vec<String> {
    let size = program.terminal_size;
    let mut buffer = Buffer::empty(Rect::new(0, 0, size.width, size.height));
    let hits = {
        let mut frame = Frame::new(&mut buffer);
        {
            let mut cx = PaintCx::new(&mut frame);
            BrowserApplicationRenderer::new().render(program, &mut cx);
        }
        frame.hits().clone()
    };
    BrowserApplicationRenderer::commit(program, &hits);
    (0..size.height)
        .map(|y| {
            (0..size.width)
                .filter_map(|x| buffer.get(Point::new(x, y)))
                .map(|cell| cell.symbol.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

fn send(program: &mut BrowserProgram, event: Event) -> Update<BrowserMessage> {
    program.update(RuntimeEvent::Terminal(event)).unwrap()
}

fn key(program: &mut BrowserProgram, code: KeyCode) -> Update<BrowserMessage> {
    send(program, Event::Key(KeyStroke::simple(code)))
}

fn with(program: &mut BrowserProgram, ch: char, modifiers: Modifiers) -> Update<BrowserMessage> {
    send(
        program,
        Event::Key(KeyStroke::with_modifiers(KeyCode::Char(ch), modifiers)),
    )
}

fn ctrl(program: &mut BrowserProgram, ch: char) -> Update<BrowserMessage> {
    with(
        program,
        ch,
        Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    )
}

fn typed(program: &mut BrowserProgram, text: &str) {
    for ch in text.chars() {
        key(program, KeyCode::Char(ch));
    }
}

fn mouse(program: &mut BrowserProgram, kind: MouseEventKind, at: Point) -> Update<BrowserMessage> {
    send(
        program,
        Event::Mouse(MouseEvent {
            kind,
            position: at,
            modifiers: MouseModifiers::default(),
        }),
    )
}

fn click(program: &mut BrowserProgram, rect: Rect) {
    let at = Point::new(rect.x + rect.width / 2, rect.y);
    mouse(program, MouseEventKind::Move, at);
    mouse(program, MouseEventKind::Down(MouseButton::Left), at);
    mouse(program, MouseEventKind::Up(MouseButton::Left), at);
}

fn last(recorded: &Recorded) -> Option<BrowserAction> {
    recorded.lock().unwrap().last().cloned()
}

#[test]
fn paints_a_browser_chrome_at_every_size() {
    for (width, height) in SIZES {
        let (mut program, _) = program(width, height);
        let rows = render(&mut program);
        let context = format!("{width}x{height}: {rows:#?}");
        assert!(rows[0].contains("Docs"), "{context}");
        assert!(rows[0].contains('×'), "{context}");
        assert!(rows[0].contains('+'), "{context}");
        // Titles are one clean line: no control characters reach the screen.
        assert!(rows[0].contains("Rust Prog"), "{context}");
        assert!(!rows[0].contains('\u{1b}'), "{context}");
        assert!(rows[1].contains('←') && rows[1].contains('↻'), "{context}");
        assert!(rows[1].contains("example.com"), "{context}");
        assert!(rows[1].contains('⋮'), "{context}");
        assert!(rows[2].starts_with('▔'), "{context}");
        let body = program.layout().body;
        assert!(
            rows[usize::from(body.y)].starts_with("Read part 1"),
            "{context}"
        );
        if width >= 100 {
            assert!(rows[1].contains("/docs/intro"), "{context}");
        }
        if width >= 110 {
            assert!(
                rows[1].contains("Visual") && rows[1].contains("Page"),
                "{context}"
            );
            assert!(rows[1].contains("native"), "{context}");
        } else if width < 100 {
            assert!(!rows[1].contains("native"), "{context}");
        }
    }
}

#[test]
fn every_toolbar_control_works_by_mouse_at_every_size() {
    for (width, height) in SIZES {
        let (mut program, recorded) = program(width, height);
        let geometry = program.chrome_geometry();
        let toolbar = geometry.toolbar.expect("toolbar");
        click(&mut program, toolbar.back);
        assert_eq!(last(&recorded), Some(BrowserAction::Back), "{width}");
        program.loading = false;
        // No forward history: the button is disabled.
        let before = recorded.lock().unwrap().len();
        click(&mut program, toolbar.forward);
        assert_eq!(recorded.lock().unwrap().len(), before, "{width}");
        click(&mut program, toolbar.reload);
        assert_eq!(last(&recorded), Some(BrowserAction::Reload), "{width}");
        // While loading, the reload button stops.
        assert!(program.is_loading());
        click(&mut program, toolbar.reload);
        assert!(!program.is_loading(), "{width}");
        match toolbar.mode.expect("mode control") {
            ModeControl::Segmented(segments) => click(&mut program, segments[2].1),
            ModeControl::Label(rect) | ModeControl::Glyph(rect) => click(&mut program, rect),
        }
        assert_eq!(program.render_mode, RenderMode::Page, "{width}");
        click(&mut program, toolbar.menu);
        assert!(program.menu.is_some(), "{width}");
        let menu = program.chrome_geometry().menu.expect("menu popup");
        // Row 8 is "Keyboard shortcuts".
        click(
            &mut program,
            Rect::new(menu.rows.x + 2, menu.rows.y + 8, 4, 1),
        );
        assert!(program.menu.is_none());
        assert_eq!(program.overlay, Some(Overlay::Help), "{width}");
        render(&mut program);
        key(&mut program, KeyCode::Escape);
        assert_eq!(program.overlay, None);
        click(&mut program, toolbar.omnibox);
        assert!(program.omnibox.editing, "{width}");
    }
}

#[test]
fn tab_strip_switches_closes_and_opens_tabs_by_mouse() {
    for (width, height) in SIZES {
        let (mut program, recorded) = program(width, height);
        let strip = program.chrome_geometry().strip.expect("strip");
        let second = strip.slots[1];
        click(
            &mut program,
            Rect::new(second.rect.x + 2, second.rect.y, 1, 1),
        );
        assert_eq!(
            last(&recorded),
            Some(BrowserAction::SwitchTab(TabId::new("tab-2"))),
            "{width}"
        );
        program.loading = false;
        click(&mut program, strip.slots[2].close);
        assert_eq!(
            last(&recorded),
            Some(BrowserAction::CloseBackgroundTab(TabId::new("tab-3")))
        );
        program.loading = false;
        click(&mut program, strip.slots[0].close);
        assert_eq!(last(&recorded), Some(BrowserAction::CloseTab));
        program.loading = false;
        let at = Point::new(second.rect.x + 1, second.rect.y);
        mouse(&mut program, MouseEventKind::Down(MouseButton::Middle), at);
        mouse(&mut program, MouseEventKind::Up(MouseButton::Middle), at);
        assert_eq!(
            last(&recorded),
            Some(BrowserAction::CloseBackgroundTab(TabId::new("tab-2")))
        );
        click(&mut program, strip.new_tab.expect("new tab button"));
        assert!(program.omnibox.editing && program.omnibox.new_tab);
        // The new tab shows in the strip while its address is typed.
        let rows = render(&mut program);
        assert!(rows[0].contains("New tab"), "{width}: {rows:?}");
    }
}

#[test]
fn hovering_styles_controls_and_shows_link_urls_in_a_bubble() {
    let (mut program, _) = program(100, 30);
    let toolbar = program.chrome_geometry().toolbar.expect("toolbar");
    let update = mouse(
        &mut program,
        MouseEventKind::Move,
        Point::new(toolbar.reload.x + 1, toolbar.reload.y),
    );
    assert_eq!(program.pointer.hovered, Some(ChromeTarget::Reload));
    assert_eq!(update.invalidation, Invalidation::Redraw);
    // Moving within the same control does not redraw.
    let update = mouse(
        &mut program,
        MouseEventKind::Move,
        Point::new(toolbar.reload.x + 2, toolbar.reload.y),
    );
    assert_eq!(update.invalidation, Invalidation::None);
    // Over a link, the bubble shows its URL at the bottom left.
    let body = program.layout().body;
    mouse(
        &mut program,
        MouseEventKind::Move,
        Point::new(body.x + 13, body.y),
    );
    assert_eq!(program.pointer.hovered, None);
    assert_eq!(
        program.pointer.link.as_deref(),
        Some("https://example.com/1")
    );
    let rows = render(&mut program);
    assert!(
        rows[usize::from(body.bottom() - 1)].starts_with(" https://example.com/1"),
        "{rows:?}"
    );
}

#[test]
fn omnibox_edits_navigates_and_opens_new_tabs() {
    let (mut program, recorded) = program(100, 30);
    program.history.record("https://example.org/guide", "Guide");
    ctrl(&mut program, 'l');
    assert!(program.omnibox.editing && !program.omnibox.new_tab);
    assert_eq!(
        program.omnibox.text(),
        "https://example.com/docs/intro?lang=en"
    );
    // The URL is selected, so typing replaces it.
    typed(&mut program, "example.org");
    assert_eq!(program.omnibox.text(), "example.org");
    let rows = render(&mut program);
    assert!(rows[1].contains("example.org"), "{rows:?}");
    // Suggestions: what was typed, then history.
    assert!(rows[3].contains("https://example.org"), "{rows:?}");
    assert!(rows.iter().any(|row| row.contains("Guide")), "{rows:?}");
    key(&mut program, KeyCode::Enter);
    assert!(!program.omnibox.editing);
    assert_eq!(
        last(&recorded),
        Some(BrowserAction::NavigateActive(
            "https://example.org".to_string()
        ))
    );
    program.loading = false;

    // Arrows pick a suggestion.
    key(&mut program, KeyCode::Char('o'));
    typed(&mut program, "guide");
    key(&mut program, KeyCode::Down);
    key(&mut program, KeyCode::Down);
    key(&mut program, KeyCode::Enter);
    assert_eq!(
        last(&recorded),
        Some(BrowserAction::NavigateActive(
            "https://example.org/guide".to_string()
        ))
    );
    program.loading = false;

    // Searches go to the search URL; Ctrl-T opens a new tab.
    ctrl(&mut program, 't');
    assert_eq!(program.omnibox.text(), "");
    typed(&mut program, "terminal browsers");
    key(&mut program, KeyCode::Enter);
    match last(&recorded) {
        Some(BrowserAction::OpenUrl(url)) => {
            assert!(url.ends_with("terminal+browsers"), "{url}");
        }
        other => panic!("{other:?}"),
    }
    program.loading = false;

    // Esc cancels; a click on an open-tab suggestion switches to it.
    ctrl(&mut program, 'l');
    key(&mut program, KeyCode::Escape);
    assert!(!program.omnibox.editing);
    ctrl(&mut program, 'l');
    typed(&mut program, "rust");
    render(&mut program);
    let popup = program.chrome_geometry().suggestions.expect("suggestions");
    click(
        &mut program,
        Rect::new(popup.rows.x + 3, popup.rows.y + 1, 1, 1),
    );
    assert_eq!(
        last(&recorded),
        Some(BrowserAction::SwitchTab(TabId::new("tab-2")))
    );
}

#[test]
fn find_bar_counts_matches_and_steps_through_them() {
    for (width, height) in SIZES {
        let (mut program, _) = program(width, height);
        ctrl(&mut program, 'f');
        assert!(program.find.open && program.find.focused);
        typed(&mut program, "part 1");
        // "part 1", "part 10", "part 11", "part 12".
        assert_eq!(program.search_position, Some((Some(0), 4)));
        let rows = render(&mut program);
        let find = program.chrome_geometry().find.expect("find bar");
        assert!(
            rows[usize::from(find.input.y)].contains("1/4"),
            "{width}: {rows:?}"
        );
        key(&mut program, KeyCode::Enter);
        assert_eq!(program.search_position, Some((Some(1), 4)));
        render(&mut program);
        click(&mut program, find.previous);
        assert_eq!(program.search_position, Some((Some(0), 4)));
        render(&mut program);
        click(&mut program, find.close);
        assert!(!program.find.open);
        // n works with the bar closed and says where it is in a toast.
        key(&mut program, KeyCode::Char('n'));
        assert_eq!(program.toasts[0].title, "Match 2 of 4");
    }
}

#[test]
fn toasts_show_then_expire() {
    let (mut program, _) = program(80, 24);
    program.notify("Saved", ToastSeverity::Info);
    program.notify("Something failed", ToastSeverity::Error);
    let rows = render(&mut program);
    assert!(
        rows.iter().any(|row| row.contains("Something failed")),
        "{rows:?}"
    );
    assert!(rows.iter().any(|row| row.contains("Saved")), "{rows:?}");
    // Clicking a toast dismisses it.
    let rect = super::toast_rects(&program)[0].expect("toast placed");
    click(&mut program, rect);
    assert_eq!(program.toasts.len(), 1);
    program.toasts[0].expires = Instant::now().checked_sub(Duration::from_secs(1));
    program
        .update(RuntimeEvent::Message(BrowserMessage::ToastTick))
        .unwrap();
    assert_eq!(program.toasts.len(), 0);
}

#[test]
fn a_long_notice_of_a_page_is_shown_in_full() {
    for (columns, rows) in [(100, 30), (60, 20)] {
        let (mut program, _) = program(columns, rows);
        program.notify_of_page(
            "Blocked a request to your local network. app.example.com tried to reach a device on \
             your local network. To allow it, add \"app.example.com\" to private_network_sites.",
        );
        let rows = render(&mut program);
        for text in [
            "Blocked a request to your local network",
            "app.example.com tried to reach",
            "To allow it",
            "private_network_sites.",
        ] {
            assert!(
                rows.iter().any(|row| row.contains(text)),
                "{text}: {rows:?}"
            );
        }
    }
}

/// Reloads, for the `generation`th time, and gets `page`.
fn load(program: &mut super::BrowserProgram, page: trowser_render::SemanticPage, generation: u64) {
    key(program, KeyCode::Char('r'));
    program
        .update(RuntimeEvent::Message(BrowserMessage::PageLoaded {
            page: Box::new(page),
            tabs: tabs(),
            generation,
        }))
        .unwrap();
}

#[test]
fn a_page_notice_stays_until_the_next_page() {
    let (mut program, _) = program(100, 30);
    let mut empty = page();
    empty.notice = Some(trowser_render::PageNotice {
        title: "This page looks empty here".to_string(),
        detail: "Chromium could not open it: Chromium is not sending requests; the desktop's \
                 keyring may be locked. Unlock it, or use a new or a temporary profile (`profile` \
                 under `[browser]`)"
            .to_string(),
        retry: true,
    });
    load(&mut program, empty, 1);
    program.notify("Saved", ToastSeverity::Info);
    program.toasts[0].expires = Instant::now().checked_sub(Duration::from_secs(1));
    program
        .update(RuntimeEvent::Message(BrowserMessage::ToastTick))
        .unwrap();
    assert_eq!(program.toasts.len(), 1, "only the other toast went away");
    let rows = render(&mut program);
    for text in [
        "This page looks empty here",
        "Press r to try again.",
        "keyring may be locked",
        "`[browser]`)",
    ] {
        assert!(
            rows.iter().any(|row| row.contains(text)),
            "{text}: {rows:?}"
        );
    }
    load(&mut program, page(), 2);
    assert!(program.toasts.is_empty(), "{:?}", program.toasts);
}

#[test]
fn loading_animates_until_the_page_arrives() {
    let (mut program, _) = program(80, 24);
    let update = key(&mut program, KeyCode::Char('r'));
    assert_eq!(update.subscriptions.len(), 1, "loading ticks start");
    let rows = render(&mut program);
    assert!(rows[1].contains('✕'), "reload becomes stop: {rows:?}");
    assert!(rows[2].contains('▀'), "progress pulse: {rows:?}");
    let generation = 1;
    let update = program
        .update(RuntimeEvent::Message(BrowserMessage::PageLoaded {
            page: Box::new(page()),
            tabs: tabs(),
            generation,
        }))
        .unwrap();
    assert!(!program.is_loading());
    assert!(
        update
            .cancelled_subscriptions
            .contains(&SubscriptionKey::new("browser.loading")),
        "ticks stop when idle"
    );
    let rows = render(&mut program);
    assert!(!rows[2].contains('▀'));
    // A stray tick after loading draws nothing.
    let update = program
        .update(RuntimeEvent::Message(BrowserMessage::LoadingTick {
            generation,
        }))
        .unwrap();
    assert_eq!(update.invalidation, Invalidation::None);
}

#[test]
fn browser_keys_reach_their_actions() {
    let (mut program, recorded) = program(100, 30);
    with(
        &mut program,
        '2',
        Modifiers {
            alt: true,
            ..Modifiers::NONE
        },
    );
    assert_eq!(
        last(&recorded),
        Some(BrowserAction::SwitchTab(TabId::new("tab-2")))
    );
    program.loading = false;
    ctrl(&mut program, 'w');
    assert_eq!(last(&recorded), Some(BrowserAction::CloseTab));
    program.loading = false;
    key(&mut program, KeyCode::Char('?'));
    assert_eq!(program.overlay, Some(Overlay::Help));
    let rows = render(&mut program);
    assert!(
        rows.iter().any(|row| row.contains("Keyboard shortcuts")),
        "{rows:?}"
    );
    assert!(rows.iter().any(|row| row.contains("Ctrl-T")), "{rows:?}");
    key(&mut program, KeyCode::Char('q'));
    assert_eq!(program.overlay, None, "q closes the panel, not the browser");
    key(&mut program, KeyCode::F(10));
    assert!(program.menu.is_some());
    key(&mut program, KeyCode::Escape);
    assert!(program.menu.is_none());
}

#[test]
fn hint_mode_draws_labels_and_prompts_in_the_bubble() {
    let (mut program, _) = program(80, 24);
    key(&mut program, KeyCode::Char('f'));
    let rows = render(&mut program);
    let body = program.layout().body;
    assert!(rows[usize::from(body.y)].starts_with("Read part 1 Aore "));
    assert!(
        rows[usize::from(body.bottom() - 1)].contains("Type a hint"),
        "{rows:?}"
    );
}

#[test]
fn tiny_terminals_do_not_panic() {
    for (width, height) in [(1, 1), (2, 2), (10, 3), (20, 5), (30, 7), (40, 8)] {
        let (mut program, _) = program(width, height);
        render(&mut program);
        ctrl(&mut program, 'f');
        ctrl(&mut program, 't');
        typed(&mut program, "x");
        key(&mut program, KeyCode::F(10));
        render(&mut program);
    }
}

#[test]
fn local_files_keep_their_name_in_a_narrow_omnibox() {
    let (mut program, _) = program(60, 20);
    program.page.url = "file:///home/someone/projects/a/very/deep/folder/notes.html".to_string();
    let rows = render(&mut program);
    assert!(rows[1].contains("…"), "{rows:?}");
    assert!(rows[1].contains("folder/notes.html"), "{rows:?}");
}

#[test]
fn omnibox_scrolls_a_long_address_and_clicks_land_in_the_scrolled_text() {
    let (mut program, _) = program(80, 24);
    ctrl(&mut program, 'l');
    key(&mut program, KeyCode::End);
    typed(
        &mut program,
        "/a/much/longer/path/than/the/omnibox/can/show/at-once",
    );
    let rows = render(&mut program);
    let toolbar = program.chrome_geometry().toolbar.expect("toolbar");
    let row = &rows[usize::from(toolbar.omnibox_text.y)];
    // The end of the address shows, not its start, and nothing wraps.
    assert!(row.contains("show/at-once"), "{rows:?}");
    assert!(!row.contains("https://"), "{rows:?}");
    let scroll = program.omnibox.input.borrow().horizontal_scroll();
    assert!(scroll > 0);
    // A click on the first visible cell puts the cursor on the character
    // shown there.
    let at = Point::new(toolbar.omnibox_text.x, toolbar.omnibox_text.y);
    mouse(&mut program, MouseEventKind::Down(MouseButton::Left), at);
    mouse(&mut program, MouseEventKind::Up(MouseButton::Left), at);
    let cursor = program.omnibox.input.borrow().buffer().cursor_byte_index();
    assert_eq!(u64::try_from(cursor).unwrap(), scroll);
    // Home scrolls back to the start.
    key(&mut program, KeyCode::Home);
    let rows = render(&mut program);
    assert!(
        rows[usize::from(toolbar.omnibox_text.y)].contains("https://example.com"),
        "{rows:?}"
    );
    assert_eq!(program.omnibox.input.borrow().horizontal_scroll(), 0);
}

#[test]
fn menu_shows_the_keys_bound_to_its_commands() {
    let (mut program, _) = program(100, 30);
    let overrides =
        std::collections::BTreeMap::from([("reload".to_string(), vec!["j".to_string()])]);
    program.set_keymap(crate::keymap::Keymap::with_overrides(&overrides).expect("keymap"));
    let toolbar = program.chrome_geometry().toolbar.expect("toolbar");
    click(&mut program, toolbar.menu);
    let rows = render(&mut program);
    let popup = program.chrome_geometry().menu.expect("menu");
    let row = |label: &str| {
        rows.iter()
            .find(|row| row.contains(label))
            .unwrap_or_else(|| panic!("{label}: {rows:?}"))
            .clone()
    };
    // The remapped key shows against the menu's right edge.
    let reload = row("Reload");
    let right = usize::from(popup.rows.right());
    let line: String = reload.chars().take(right).collect();
    assert!(line.ends_with(" j "), "{rows:?}");
    assert!(row("Find in page").contains(" / "), "{rows:?}");
}

#[test]
fn hovering_a_tab_shows_its_hover_background() {
    let (mut program, _) = program(100, 30);
    let strip = program.chrome_geometry().strip.expect("strip");
    let second = strip.slots[1];
    let hover = program.chrome_theme.palette.tab_hover;
    let background_at = |program: &BrowserProgram, x: u16| {
        let size = program.terminal_size;
        let mut buffer = Buffer::empty(Rect::new(0, 0, size.width, size.height));
        {
            let mut frame = Frame::new(&mut buffer);
            let mut cx = PaintCx::new(&mut frame);
            BrowserApplicationRenderer::new().render(program, &mut cx);
        }
        buffer
            .get(Point::new(x, second.rect.y))
            .and_then(|cell| cell.style.bg)
    };
    let glyph = second.rect.x + 1;
    assert_ne!(background_at(&program, glyph), Some(hover));
    mouse(
        &mut program,
        MouseEventKind::Move,
        Point::new(second.rect.x + 4, second.rect.y),
    );
    assert_eq!(program.pointer.hovered, Some(ChromeTarget::Tab(1)));
    // The whole tab takes the hover background, its site glyph too.
    assert_eq!(background_at(&program, glyph), Some(hover));
    assert_eq!(background_at(&program, second.rect.x + 6), Some(hover));
    // A sleeping tab is hoverable as well.
    let third = strip.slots[2];
    mouse(
        &mut program,
        MouseEventKind::Move,
        Point::new(third.rect.x + 4, third.rect.y),
    );
    assert_eq!(background_at(&program, third.rect.x + 6), Some(hover));
}

#[test]
fn the_console_shows_what_the_active_tab_logged() {
    let logged = |texts: &[&str]| {
        let mut log = trowser_browser::ConsoleLog::new();
        for text in texts {
            log.log(trowser_browser::ConsoleLevel::Error, text, None);
        }
        log.read(None, 100, 1000)
    };
    for (width, height) in SIZES {
        let (mut program, recorded) = program(width, height);
        key(&mut program, KeyCode::F(12));
        let Some(BrowserAction::Console { tab, after, .. }) = last(&recorded) else {
            panic!("asked for the console");
        };
        assert_eq!((tab.as_str(), after), ("tab-1", None));
        let answer = |program: &mut BrowserProgram, tab: &str, result| {
            let tab = TabId::new(tab);
            let message = BrowserMessage::ConsoleRead { tab, result };
            program.update(RuntimeEvent::Message(message)).unwrap()
        };
        let update = answer(&mut program, "tab-1", Ok(logged(&["one\nE two"])));
        assert_eq!(update.invalidation, Invalidation::Redraw);
        let rows = render(&mut program);
        let area = program.console_area().expect("open");
        let first = usize::from(area.y);
        assert!(rows[first].starts_with(" Console"), "{rows:#?}");
        assert_eq!(rows[first + 1], " E one", "{rows:#?}");
        assert_eq!(rows[first + 2], "   | E two", "{rows:#?}");

        // It asks on from what it has, and quietly when nothing is new.
        let asked = recorded.lock().unwrap().len();
        let next = logged(&["one\nE two"]).next;
        let part = trowser_browser::ConsolePart {
            next,
            ..Default::default()
        };
        let update = answer(&mut program, "tab-1", Ok(part));
        assert_eq!(update.invalidation, Invalidation::None);
        assert_eq!(recorded.lock().unwrap().len(), asked + 1);
        assert!(matches!(
            last(&recorded),
            Some(BrowserAction::Console { after, .. }) if after == next
        ));

        key(&mut program, KeyCode::Char('y'));
        assert_eq!(
            last(&recorded),
            Some(BrowserAction::Copy("E one\n  | E two\n".to_string()))
        );
        key(&mut program, KeyCode::Char('c'));
        assert!(matches!(
            last(&recorded),
            Some(BrowserAction::Console { clear: true, .. })
        ));

        // Another tab has its own; a late answer for this one is not mixed in.
        let mut other = tabs();
        other[0].active = false;
        other[1].active = true;
        program.set_tabs(other);
        program
            .update(RuntimeEvent::Message(BrowserMessage::ToastTick))
            .unwrap();
        assert!(matches!(
            last(&recorded),
            Some(BrowserAction::Console { tab, after: None, .. }) if tab.as_str() == "tab-2"
        ));
        answer(&mut program, "tab-1", Ok(logged(&["late"])));
        answer(&mut program, "tab-2", Err("no\u{1b}[2J".to_string()));
        let rows = render(&mut program).join("\n");
        assert!(!rows.contains("late") && !rows.contains('\u{1b}'), "{rows}");

        // A click on it does not reach the page.
        let asked = recorded.lock().unwrap().len();
        click(&mut program, area);
        assert_eq!(recorded.lock().unwrap().len(), asked);
        key(&mut program, KeyCode::Escape);
        assert!(program.console.is_none());
        // Closed, it asks for nothing.
        let update = answer(&mut program, "tab-2", Ok(logged(&["x"])));
        assert_eq!(update.invalidation, Invalidation::None);
        assert_eq!(recorded.lock().unwrap().len(), asked);
    }
}
