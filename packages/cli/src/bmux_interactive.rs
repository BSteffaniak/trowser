//! BMUX interactive runtime orchestration for the trowser CLI.

use std::io::{Write, stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use bmux_image::ImageConfig;
use bmux_tui::capabilities::{TerminalCapabilities, TerminalColorDepth};
use bmux_tui::geometry::Rect;
use bmux_tui::terminal::{ScrollRegionAcceleration, Terminal};
use bmux_tui::terminal_io::{TerminalGuard, terminal_size};
use bmux_tui_runtime::{
    ImageTerminalPresenter, Runtime, RuntimeConfig, RuntimeError, TerminalInput,
};
use trowser_client::TrowserClient;
use trowser_config::{TrowserConfig, UiIconsConfig, UiThemeConfig};
use trowser_ipc::{BackendPreference, Request, Response, ViewportHint, VisualImages};
use trowser_ipc::{ConsoleCursor, ConsolePart};
use trowser_terminal::application::BrowserApplicationRenderer;
use trowser_terminal::icons::IconSet;
use trowser_terminal::keymap::Keymap;
use trowser_terminal::layout::{BrowserLayout, document_width};
use trowser_terminal::runtime::{
    BrowserAction, BrowserEffect, BrowserMessage, BrowserProgram, ClientView, SCROLL_SYNC_DELAY,
    UiOptions,
};
use trowser_terminal::theme::{ChromeTheme, ThemeVariant};
use trowser_terminal::visual::{
    FrameShift, IslandPixels, MatchKey, PageMatch, RasterWant, VisualBase, VisualLoaded,
    VisualRequest,
};

use crate::clipboard::Clipboard;
use crate::console::OLDER_DAEMON;
use crate::{
    activate_or_click_control, activate_or_follow_link, navigation_and_snapshot, snapshot_tab,
};

/// How long after its load, and how often, a page that still settles is read again. (The daemon
/// reads one that waits for a request every 500 ms at most.)
const LOOK_AGAIN_DELAY: std::time::Duration = std::time::Duration::from_millis(600);

/// How long the daemon may keep a client waiting for the next frame of its page.
const VISUAL_WAIT_MS: u32 = 20_000;

/// How many entries of the console are asked for at once.
const CONSOLE_ENTRIES: u32 = 500;

pub async fn run(
    client: TrowserClient,
    config: &TrowserConfig,
    initial_page: trowser_render::SemanticPage,
    initial_url: Option<String>,
    backend: Option<BackendPreference>,
) -> Result<u8> {
    let size = terminal_size()?;
    if size.width < 2 || size.height < 2 {
        anyhow::bail!(
            "interactive terminal is too small ({}x{}); resize it to at least 2x2 and retry",
            size.width,
            size.height
        );
    }
    // Validate key bindings before taking over the terminal.
    let keymap = Keymap::with_overrides(&config.keys)?;
    let terminal_caps = TerminalCapabilities::detect();
    let mut program = configured_program(initial_page, size, keymap, config, terminal_caps);
    program.about = about_rows(config, terminal_caps, backend);
    let clipboard = Clipboard::default();
    program.set_effect(effect_factory(client.clone(), backend, clipboard.clone()));
    let startup =
        Some(initial_url.map_or(BrowserAction::LoadActiveSnapshot, BrowserAction::OpenUrl));

    let mut guard = TerminalGuard::enter(stdout())?;
    let capabilities = bmux_image::host_caps::detect_from_env();
    program.graphics = config.render.images && capabilities.any_supported();
    let graphics = graphics_label(program.graphics);
    program.about.push(("Graphics".to_string(), graphics));
    let writer = guard
        .writer_mut()
        .ok_or_else(|| anyhow::anyhow!("terminal writer unavailable"))?;
    let writer = clipboard.writer(writer);
    let mut terminal = Terminal::new(writer, Rect::new(0, 0, size.width, size.height));
    // Chrome colors are truecolor; BMUX reduces them for 256- and 16-color
    // terminals (the theme already picked ANSI colors for 16).
    terminal.set_color_depth(terminal_caps.color_depth);
    // The presenter spans the whole terminal, as `Auto` requires. Left/right
    // margins (`AutoWithMargins`) stay off: not every terminal implements them.
    terminal.set_scroll_region_acceleration(if config.render.scroll_regions {
        ScrollRegionAcceleration::Auto
    } else {
        ScrollRegionAcceleration::Off
    });
    let renderer = Arc::new(Mutex::new(BrowserApplicationRenderer::new()));
    let render_state = Arc::clone(&renderer);
    let presenter = ImageTerminalPresenter::with_commit(
        terminal,
        move |program: &mut BrowserProgram, frame: &mut bmux_tui::paint::PaintCx<'_, '_>| {
            render_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .render(program, frame);
        },
        |program: &mut BrowserProgram,
         hits: &bmux_tui::hit::HitMap,
         _: &bmux_tui::focus::FocusTrap| {
            BrowserApplicationRenderer::commit(program, hits);
        },
        capabilities,
        ImageConfig {
            enabled: config.render.images,
            ..ImageConfig::default()
        },
    );
    let (runtime, handle) = Runtime::new(program, presenter, RuntimeConfig::default());
    if let Some(action) = startup {
        handle
            .try_send(BrowserMessage::StartAction(action))
            .map_err(|_| anyhow::anyhow!("failed to queue initial browser navigation"))?;
    }
    let input = TerminalInput::start::<BrowserProgram>(handle, |error| BrowserMessage::Failed {
        message: error.to_string(),
        generation: u64::MAX,
    });
    // The runtime restores presentation state (images, pointer) before returning.
    let result = Box::pin(runtime.run()).await;
    let mut input = input;
    input.shutdown().await;
    let presenter_error = match result {
        Ok(output) => {
            drop(output);
            None
        }
        Err(RuntimeError::Program {
            cleanup_error,
            output,
            ..
        }) => {
            drop(output);
            cleanup_error
        }
        Err(RuntimeError::Presenter {
            error,
            cleanup_error,
            output,
        }) => {
            drop(output);
            Some(cleanup_error.unwrap_or(error))
        }
    };
    let leave = guard.leave();
    // BMUX frames hide the cursor, but its guard does not show it again on
    // leave; without this the user's shell inherits a hidden cursor.
    let cursor = show_cursor();
    if let Some(error) = presenter_error {
        return Err(error.into());
    }
    leave?;
    cursor?;
    Ok(0)
}

/// The browser state for `page` with the configured keys, mode and chrome.
fn configured_program(
    page: trowser_render::SemanticPage,
    size: bmux_tui::geometry::Size,
    keymap: Keymap,
    config: &TrowserConfig,
    caps: TerminalCapabilities,
) -> BrowserProgram {
    let mut program = BrowserProgram::new(page, size);
    program.set_keymap(keymap);
    program.set_render_mode_preference(match config.render.mode {
        trowser_config::RenderModeConfig::Visual => trowser_terminal::RenderMode::Visual,
        trowser_config::RenderModeConfig::Reader => trowser_terminal::RenderMode::Reader,
        trowser_config::RenderModeConfig::Page => trowser_terminal::RenderMode::Page,
    });
    program.set_ui(ui_options(config, caps));
    program
}

/// Chrome theme, icons and search URL from the `[ui]` config.
fn ui_options(config: &TrowserConfig, caps: TerminalCapabilities) -> UiOptions {
    let variant = match config.ui.theme {
        UiThemeConfig::Dark => ThemeVariant::Dark,
        UiThemeConfig::Light => ThemeVariant::Light,
        UiThemeConfig::Auto => ThemeVariant::for_background(caps.background),
    };
    UiOptions {
        theme: ChromeTheme::new(variant, caps.color_depth),
        icons: match config.ui.icons {
            UiIconsConfig::Unicode => IconSet::Unicode,
            UiIconsConfig::Nerd => IconSet::Nerd,
            UiIconsConfig::Ascii => IconSet::Ascii,
        },
        search_url: config.ui.search_url.clone(),
    }
}

/// Rows of the About panel.
fn about_rows(
    config: &TrowserConfig,
    caps: TerminalCapabilities,
    backend: Option<BackendPreference>,
) -> Vec<(String, String)> {
    let engine = match backend {
        Some(BackendPreference::Native) => "native".to_string(),
        Some(BackendPreference::Cdp) => "chromium (CDP)".to_string(),
        Some(BackendPreference::Auto) | None => {
            format!("{} (configured)", config.browser.backend.as_str())
        }
    };
    let colors = match caps.color_depth {
        TerminalColorDepth::TrueColor => "truecolor",
        TerminalColorDepth::Ansi256 => "256 colors",
        TerminalColorDepth::Ansi16 => "16 colors",
        TerminalColorDepth::Monochrome => "monochrome",
    };
    vec![
        ("Version".to_string(), env!("CARGO_PKG_VERSION").to_string()),
        ("Engine".to_string(), engine),
        ("Colors".to_string(), colors.to_string()),
        (
            "Scroll regions".to_string(),
            if config.render.scroll_regions {
                "on"
            } else {
                "off"
            }
            .to_string(),
        ),
    ]
}

fn graphics_label(graphics: bool) -> String {
    if graphics {
        "terminal images".to_string()
    } else {
        "text fallback".to_string()
    }
}

fn show_cursor() -> std::io::Result<()> {
    let mut out = stdout();
    out.write_all(b"\x1b[?25h")?;
    out.flush()
}

fn effect_factory(
    client: TrowserClient,
    backend: Option<BackendPreference>,
    clipboard: Clipboard,
) -> BrowserEffect {
    // Whether the daemon knows how to wait.
    let waits = Arc::new(AtomicBool::new(true));
    Arc::new(move |action, generation, view| {
        let client = client.clone();
        if let BrowserAction::VisualWait { tab, frame, wake } = action {
            return visual_wait_command(client, Arc::clone(&waits), (tab, frame), wake, generation);
        }
        if let BrowserAction::Copy(text) = action {
            clipboard.copy(&text);
            return bmux_tui_runtime::Command::concurrent(async { None });
        }
        if let BrowserAction::Console {
            tab,
            after,
            clear,
            delay,
        } = action
        {
            return console_command(client, tab, (after, clear), delay);
        }
        if let BrowserAction::ScrollTo(y_px) = action {
            return scroll_sync_command(client, y_px, generation, view.size);
        }
        if let BrowserAction::Visual {
            request,
            cols,
            rows,
            base,
            find,
            images,
            scroll_row,
        } = action
        {
            let query = VisualQuery {
                find,
                images,
                scroll_row,
            };
            return visual_command(client, request, (cols, rows), base, query, generation);
        }
        if let BrowserAction::PrintPreview { cols } = action {
            return bmux_tui_runtime::Command::replace(
                bmux_tui_runtime::CommandKey::new("browser.navigation"),
                async move {
                    Some(match print_preview(&client, cols).await {
                        Ok(pages) => BrowserMessage::PrintPreview { pages, generation },
                        Err(error) => BrowserMessage::Failed {
                            message: error.to_string(),
                            generation,
                        },
                    })
                },
            );
        }
        if let BrowserAction::Settle(tab_id) = action {
            return settle_command(client, tab_id, generation, true);
        }
        if let BrowserAction::LookAgain(tab_id) = action {
            return settle_command(client, tab_id, generation, false);
        }
        if let BrowserAction::CloseBackgroundTab(tab_id) = action {
            return bmux_tui_runtime::Command::replace(
                bmux_tui_runtime::CommandKey::new("browser.navigation"),
                async move {
                    let result = close_background_tab(&client, tab_id).await;
                    Some(match result {
                        Ok(tabs) => BrowserMessage::TabsUpdated { tabs, generation },
                        Err(error) => BrowserMessage::Failed {
                            message: error.to_string(),
                            generation,
                        },
                    })
                },
            );
        }
        bmux_tui_runtime::Command::replace(
            bmux_tui_runtime::CommandKey::new("browser.navigation"),
            async move {
                let result = execute_action(&client, action, view, backend).await;
                Some(match result {
                    Ok(page) => {
                        let tabs = list_tabs(&client).await.unwrap_or_default();
                        BrowserMessage::PageLoaded {
                            page: Box::new(page),
                            tabs,
                            generation,
                        }
                    }
                    Err(error) => BrowserMessage::Failed {
                        message: error.to_string(),
                        generation,
                    },
                })
            },
        )
    })
}

/// Debounced background scroll sync.
///
/// Each local scroll replaces the pending sync, so the daemon only scrolls and
/// re-extracts the page once scrolling pauses. Failures are dropped: the local
/// view is already correct and the next sync or navigation retries.
fn scroll_sync_command(
    client: TrowserClient,
    y_px: u32,
    generation: u64,
    size: bmux_tui::geometry::Size,
) -> bmux_tui_runtime::Command<BrowserMessage> {
    bmux_tui_runtime::Command::replace(
        bmux_tui_runtime::CommandKey::new("browser.scroll-sync"),
        async move {
            tokio::time::sleep(SCROLL_SYNC_DELAY).await;
            let viewport = Some(viewport_for(size));
            let page = navigation_and_snapshot(&client, Request::ScrollTo { y_px, viewport })
                .await
                .ok()?;
            Some(BrowserMessage::ScrollSynced {
                page: Box::new(page),
                generation,
            })
        },
    )
}

/// Reads a page that is shown already once it has settled (`to_the_end`), or in a moment, while
/// it still does. Failures are dropped: the page stays as it is shown.
fn settle_command(
    client: TrowserClient,
    tab_id: trowser_session_models::TabId,
    generation: u64,
    to_the_end: bool,
) -> bmux_tui_runtime::Command<BrowserMessage> {
    let key = if to_the_end {
        "browser.settle"
    } else {
        "browser.look-again"
    };
    bmux_tui_runtime::Command::replace(bmux_tui_runtime::CommandKey::new(key), async move {
        if to_the_end {
            // (Whatever comes of it, the page is as good as it gets then.)
            let _ = client.settle(Some(tab_id.clone()), crate::SETTLE_MS).await;
        } else {
            tokio::time::sleep(LOOK_AGAIN_DELAY).await;
        }
        let page = snapshot_tab(&client, tab_id, None).await.ok()?;
        Some(BrowserMessage::PageSettled {
            page: Box::new(page),
            tabs: list_tabs(&client).await.ok()?,
            generation,
            done: to_the_end,
        })
    })
}

/// What a visual frame should carry besides the layout.
struct VisualQuery {
    /// The search query whose matches it carries.
    find: Option<String>,
    /// The islands whose pixels it carries.
    images: Option<RasterWant>,
    /// The document row the view starts at.
    scroll_row: Option<u32>,
}

/// The next frame of a page is asked for once the daemon says that there is something to see
/// (`shown` is the tab and its frame on screen), or after `wake` if it cannot.
///
/// A new visual request takes the place of the wait: they share a key.
fn visual_wait_command(
    client: TrowserClient,
    waits: Arc<AtomicBool>,
    shown: (trowser_session_models::TabId, u64),
    wake: std::time::Duration,
    generation: u64,
) -> bmux_tui_runtime::Command<BrowserMessage> {
    bmux_tui_runtime::Command::replace(
        bmux_tui_runtime::CommandKey::new("browser.visual"),
        async move {
            wait_for_news(&client, &waits, shown, wake).await;
            Some(BrowserMessage::VisualTick { generation })
        },
    )
}

async fn wait_for_news(
    client: &TrowserClient,
    waits: &AtomicBool,
    (tab, frame): (trowser_session_models::TabId, u64),
    wake: std::time::Duration,
) {
    if waits.load(Ordering::Relaxed) {
        match client.visual_wait(tab, frame, VISUAL_WAIT_MS).await {
            Ok(true) => return,
            Ok(false) => waits.store(false, Ordering::Relaxed),
            Err(_) => {}
        }
    }
    tokio::time::sleep(wake).await;
}

/// Reads the console of `tab` after `delay`. A newer request takes its place.
fn console_command(
    client: TrowserClient,
    tab: trowser_session_models::TabId,
    (after, clear): (Option<ConsoleCursor>, bool),
    delay: std::time::Duration,
) -> bmux_tui_runtime::Command<BrowserMessage> {
    bmux_tui_runtime::Command::replace(
        bmux_tui_runtime::CommandKey::new("browser.console"),
        async move {
            tokio::time::sleep(delay).await;
            let result = read_console(&client, tab.clone(), after, clear).await;
            let result = result.map_err(|error| error.to_string());
            Some(BrowserMessage::ConsoleRead { tab, result })
        },
    )
}

/// What the pages of a tab logged after `after`; with `clear`, that is forgotten first.
async fn read_console(
    client: &TrowserClient,
    tab: trowser_session_models::TabId,
    after: Option<ConsoleCursor>,
    clear: bool,
) -> Result<ConsolePart> {
    if clear && !client.clear_console(Some(tab.clone())).await? {
        anyhow::bail!(OLDER_DAEMON);
    }
    let answer = client.console(Some(tab), after, CONSOLE_ENTRIES).await?;
    let (_, part) = answer.ok_or_else(|| anyhow::anyhow!(OLDER_DAEMON))?;
    Ok(part)
}

/// One visual-mode request: input and/or a layout of the active native tab,
/// applied to the frame the program holds.
fn visual_command(
    client: TrowserClient,
    request: VisualRequest,
    (cols, rows): (u16, u16),
    base: Option<VisualBase>,
    query: VisualQuery,
    generation: u64,
) -> bmux_tui_runtime::Command<BrowserMessage> {
    bmux_tui_runtime::Command::replace(
        bmux_tui_runtime::CommandKey::new("browser.visual"),
        async move {
            Some(
                match visual_request(&client, request, (cols, rows), base, query).await {
                    Ok(loaded) => BrowserMessage::VisualLoaded {
                        loaded: Box::new(loaded),
                        generation,
                    },
                    Err(error) => BrowserMessage::VisualFailed {
                        message: error.to_string(),
                        generation,
                    },
                },
            )
        },
    )
}

async fn visual_request(
    client: &TrowserClient,
    request: VisualRequest,
    (cols, rows): (u16, u16),
    base: Option<VisualBase>,
    query: VisualQuery,
) -> Result<VisualLoaded> {
    let VisualQuery {
        find,
        images,
        scroll_row,
    } = query;
    let images = images.map(|images| VisualImages {
        want: images.want,
        held: images.held,
    });
    let viewport = ViewportHint {
        scroll_row,
        ..ViewportHint::from_terminal_cells(cols, rows)
    };
    let base_frame = base.as_ref().map(|base| base.frame);
    let request = match request {
        VisualRequest::Snapshot => Request::VisualSnapshot {
            viewport,
            base: base_frame,
            find,
            images,
        },
        VisualRequest::Input(events) => Request::VisualInput {
            events,
            viewport,
            base: base_frame,
            find,
            images,
        },
        VisualRequest::RevealMatch(key) => Request::VisualRevealMatch {
            viewport,
            base: base_frame,
            find: find.unwrap_or_default(),
            context: key.context,
            source: key.source,
            images,
        },
    };
    let update = match client.send(&request).await? {
        Response::Visual(update) => *update,
        Response::Error { message } => anyhow::bail!(message),
        unexpected => anyhow::bail!("unexpected visual response: {unexpected:?}"),
    };
    let held = base
        .as_ref()
        .filter(|base| Some(base.frame) == update.frame.base)
        .map(|base| base.snapshot.as_ref());
    let snapshot = update.frame.apply(held)?;
    let tabs = if update.navigated {
        list_tabs(client).await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let shift = update.frame.base.zip(update.frame.shifted());
    Ok(VisualLoaded {
        tab: update.tab_id,
        base: VisualBase {
            frame: update.frame.generation,
            snapshot: Arc::new(snapshot),
        },
        shift: shift.map(|(base, (rows, by))| FrameShift { base, rows, by }),
        url: update.url,
        title: update.title,
        focus: update.focus,
        navigated: update.navigated,
        notice: update.notice,
        reveal: update.reveal,
        unconsumed_scroll: update.unconsumed_scroll,
        matches: update
            .matches
            .into_iter()
            .map(|found| PageMatch {
                rects: found.rects,
                key: MatchKey {
                    context: found.context,
                    source: found.source,
                },
                hidden: found.hidden,
            })
            .collect(),
        wake: update
            .wake_ms
            .map(|ms| std::time::Duration::from_millis(u64::from(ms))),
        rasters: update
            .rasters
            .into_iter()
            .map(|raster| IslandPixels {
                island: raster.island,
                hash: raster.hash,
                pixels: raster.pixels,
            })
            .collect(),
        tabs,
    })
}

/// The active tab laid out for print on A4 pages scaled to fit `cols` cells (cells twice as
/// tall as wide), each page painted to cells.
async fn print_preview(
    client: &TrowserClient,
    cols: u16,
) -> Result<Vec<bmux_html_models::LayoutSnapshot>> {
    let page = trowser_ipc::PrintSettings::a4(1, 1);
    let width = u16::try_from(page.page_width.div_ceil(u32::from(cols.max(1))))
        .unwrap_or(u16::MAX)
        .max(1);
    let settings = trowser_ipc::PrintSettings::a4(width, width.saturating_mul(2));
    match client
        .send(&Request::Print {
            tab_id: None,
            settings,
        })
        .await?
    {
        Response::Printed { pages } => Ok(pages.into_iter().map(|page| page.snapshot).collect()),
        Response::Error { message } => anyhow::bail!(message),
        unexpected => anyhow::bail!("unexpected print response: {unexpected:?}"),
    }
}

/// Close a tab other than the active one and list the tabs left.
async fn close_background_tab(
    client: &TrowserClient,
    tab_id: trowser_session_models::TabId,
) -> Result<Vec<trowser_session_models::TabSummary>> {
    match client.send(&Request::CloseTab { tab_id }).await? {
        Response::Error { message } => anyhow::bail!(message),
        _ => list_tabs(client).await,
    }
}

/// The document viewport of a terminal of `size`: the body under the chrome.
fn viewport_for(size: bmux_tui::geometry::Size) -> ViewportHint {
    let body = BrowserLayout::for_size(size).body;
    ViewportHint::from_terminal_cells(document_width(size.width), body.height.max(1))
}

async fn execute_action(
    client: &TrowserClient,
    action: BrowserAction,
    view: ClientView,
    backend: Option<BackendPreference>,
) -> Result<trowser_render::SemanticPage> {
    let viewport = Some(ViewportHint {
        scroll_row: view.scroll_row,
        ..viewport_for(view.size)
    });
    match action {
        BrowserAction::LoadActiveSnapshot => active_snapshot_for(client, viewport).await,
        BrowserAction::OpenUrl(url) => {
            let response = client
                .send(&Request::Open {
                    url: crate::resolve_url(&url),
                    viewport,
                    backend,
                })
                .await?;
            let Response::Opened { tab_id } = response else {
                anyhow::bail!("unexpected open response: {response:?}");
            };
            snapshot_tab(client, tab_id, None).await
        }
        BrowserAction::NavigateActive(url) => {
            let url = crate::resolve_url(&url);
            navigation_and_snapshot(client, Request::NavigateActive { url, viewport }).await
        }
        BrowserAction::Back => navigation_and_snapshot(client, Request::Back { viewport }).await,
        BrowserAction::Forward => {
            navigation_and_snapshot(client, Request::Forward { viewport }).await
        }
        BrowserAction::Reload => {
            navigation_and_snapshot(client, Request::Reload { viewport }).await
        }
        BrowserAction::FollowLink { link_id, action_id } => {
            activate_or_follow_link(client, link_id, action_id, viewport).await
        }
        BrowserAction::ClickControl {
            control_id,
            action_id,
        } => activate_or_click_control(client, control_id, action_id, viewport).await,
        BrowserAction::InputControl {
            control_id,
            action_id,
            text,
        } => crate::input_control_or_action(client, control_id, action_id, text, viewport).await,
        // Normally routed through `scroll_sync_command`; kept for completeness.
        BrowserAction::ScrollTo(y_px) => {
            navigation_and_snapshot(client, Request::ScrollTo { y_px, viewport }).await
        }
        BrowserAction::SwitchTab(tab_id) => {
            switch_tab(client, Request::SwitchTab { tab_id }, viewport).await
        }
        BrowserAction::NextTab => switch_tab(client, Request::NextTab, viewport).await,
        BrowserAction::PreviousTab => switch_tab(client, Request::PreviousTab, viewport).await,
        BrowserAction::CloseTab => crate::close_active_tab_and_snapshot(client, viewport).await,
        BrowserAction::CloseAllTabs => {
            crate::close_all_tabs(client).await?;
            Ok(crate::empty_page("Press Ctrl-T or o to open a page."))
        }
        // Routed through commands of their own.
        BrowserAction::Visual { .. }
        | BrowserAction::VisualWait { .. }
        | BrowserAction::Console { .. }
        | BrowserAction::Copy(_)
        | BrowserAction::CloseBackgroundTab(_)
        | BrowserAction::Settle(_)
        | BrowserAction::LookAgain(_)
        | BrowserAction::PrintPreview { .. } => {
            anyhow::bail!("not a page navigation")
        }
        BrowserAction::ActivateAction(action_id) => {
            navigation_and_snapshot(
                client,
                Request::ActivateAction {
                    action_id,
                    viewport,
                },
            )
            .await
        }
    }
}

async fn switch_tab(
    client: &TrowserClient,
    request: Request,
    viewport: Option<ViewportHint>,
) -> Result<trowser_render::SemanticPage> {
    let tab_id = crate::navigate(client, request).await?;
    snapshot_tab(client, tab_id, viewport).await
}

async fn list_tabs(client: &TrowserClient) -> Result<Vec<trowser_session_models::TabSummary>> {
    match client.send(&Request::ListTabs).await? {
        Response::Tabs(snapshot) => Ok(snapshot.tabs),
        unexpected => anyhow::bail!("unexpected tabs response: {unexpected:?}"),
    }
}

async fn active_snapshot_for(
    client: &TrowserClient,
    viewport: Option<ViewportHint>,
) -> Result<trowser_render::SemanticPage> {
    match client.send(&Request::ActiveSnapshot { viewport }).await? {
        Response::ActiveSnapshot { page, .. } => Ok(page),
        unexpected => anyhow::bail!("unexpected active snapshot response: {unexpected:?}"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use trowser_client::TrowserClient;
    use trowser_config::ConfigPaths;
    use trowser_session_models::TabId;

    /// With a daemon from before [`trowser_ipc::Request::VisualWait`], which drops the
    /// connection that asks, frames are asked for after `wake`; it is asked once.
    #[tokio::test]
    async fn frames_of_older_daemons_come_by_the_clock() {
        let root = std::env::temp_dir().join(format!("trowser-older-{}", std::process::id()));
        let paths = ConfigPaths::rooted(&root);
        let socket = paths.server_socket_path();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = TrowserClient::new(paths);
        let (waits, asked) = (AtomicBool::new(true), AtomicUsize::new(0));
        let daemon = async {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                asked.fetch_add(1, Ordering::Relaxed);
                let length = tokio::io::AsyncReadExt::read_u32(&mut stream)
                    .await
                    .unwrap();
                let mut request = vec![0; length as usize];
                tokio::io::AsyncReadExt::read_exact(&mut stream, &mut request)
                    .await
                    .unwrap();
            }
        };
        let frames = async {
            for _ in 0..3 {
                let start = Instant::now();
                let shown = (TabId::new("tab-0"), 1);
                let wake = Duration::from_millis(100);
                super::wait_for_news(&client, &waits, shown, wake).await;
                let waited = start.elapsed();
                assert!((wake..wake * 20).contains(&waited), "{waited:?}");
            }
        };
        tokio::select! {
            () = daemon => {}
            () = frames => {}
        }
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
