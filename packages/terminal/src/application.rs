//! BMUX frame composition for the interactive trowser application.
//!
//! Browser chrome (tab strip, toolbar with omnibox, progress edge), the
//! document, and floating UI (status bubble, find bar, toasts, popups and
//! modal panels).
//!
//! Every control is placed by [`crate::layout::ChromeGeometry`], the same
//! geometry the input router hit-tests against.

use std::cell::{Cell, RefCell};

use bmux_tui::chrome::Border;
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::composition::{Stack, Surface};
use bmux_tui::geometry::{Insets, Rect, Size};
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::{display_width, truncate_to_display_width};
use bmux_tui_components::button::{ButtonComponent, ButtonState};
use bmux_tui_components::dialog::{Dialog, DialogComponent};
use bmux_tui_components::menu::{Menu, MenuPolicy};
use bmux_tui_components::modal_frame::{ModalFrame, ModalFrameComponent, ModalSizing};
use bmux_tui_components::progress_bar::{
    ProgressBarComponent, ProgressBarPolicy, ProgressBarValue,
};
use bmux_tui_components::selectable_list::SelectableList;
use bmux_tui_components::tab_bar::{TabBarComponent, TabBarPolicy, TabBarState, TabItem};
use bmux_tui_components::text_input::{TextInputComponent, TextInputState};
use bmux_tui_components::toast_stack::{
    ToastBody, ToastItem, ToastPlacement, ToastStack, ToastStackComponent, ToastStackPolicy,
    ToastStackState,
};
use trowser_browser::{ConsoleKind, ConsoleLevel};

use crate::icons::Icons;
use crate::layout::{BrowserLayout, ChromeTarget, FindBar, ModeControl, Popup, TabStrip, Toolbar};
use crate::omnibox::{Security, chrome_text, site_initial, url_parts};
use crate::runtime::{
    BrowserProgram, CONFIRM_DIALOG_ID, ConsoleRow, Overlay, PROMPT_POLICY, PromptState,
    confirm_close_all_actions, console_rows_area, fit,
};
use crate::theme::{ChromeTheme, DocumentTheme};
use crate::visual::VisualScrollTracker;

/// Retained component state used while rendering the interactive application.
#[derive(Default)]
pub struct BrowserApplicationRenderer {
    visual_scroll: VisualScrollTracker,
}

impl BrowserApplicationRenderer {
    /// Create empty retained component state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Render one application frame.
    pub fn render(&mut self, program: &BrowserProgram, frame: &mut PaintCx<'_, '_>) {
        let layout = render_browser_frame(program, frame);
        match (layout, program.shown_visual_page()) {
            (Some(layout), Some(page)) => self.visual_scroll.hint(frame, page, layout.body),
            _ => self.visual_scroll.reset(),
        }
    }

    /// Commit the exact interaction scene after successful presentation.
    pub fn commit(program: &mut BrowserProgram, hits: &bmux_tui::hit::HitMap) {
        program.commit_interactions(hits.clone());
    }
}

/// Paint the complete interactive trowser surface into one BMUX frame.
///
/// Returns the layout painted, or `None` when the frame has no area.
pub fn render_browser_frame(
    program: &BrowserProgram,
    frame: &mut PaintCx<'_, '_>,
) -> Option<BrowserLayout> {
    let area = frame.clip();
    frame.fill(LocalRect::terminal(area), " ", Style::new());
    if area.is_empty() {
        return None;
    }
    let geometry = program.chrome_geometry();
    let layout = geometry.layout;
    let theme = program.chrome_theme;

    if let (Some(row), Some(strip)) = (layout.tabs, &geometry.strip) {
        render_tab_strip(program, &theme, row, strip, frame);
    }
    if let (Some(row), Some(toolbar)) = (layout.toolbar, &geometry.toolbar) {
        render_toolbar(program, &theme, row, toolbar, frame);
    }
    if let Some(row) = layout.edge {
        render_edge(program, &theme, row, frame);
    }

    program.paint_document(frame, layout.body);
    render_hint_labels(program, layout.body, frame);
    render_console(program, &theme, frame);

    if let Some(prompt) = &program.prompt
        && prompt.is_editable()
    {
        render_prompt_bar(program, &theme, prompt, layout.body, frame);
    } else if let (Some(rect), Some(bubble)) = (geometry.bubble, program.bubble()) {
        render_bubble(&theme, rect, &bubble.text, bubble.prompt, frame);
    }
    if let Some(find) = &geometry.find {
        render_find_bar(program, &theme, find, frame);
    }
    render_toasts(program, &theme, frame);
    if let Some(popup) = &geometry.suggestions {
        render_suggestions(program, &theme, popup, frame);
    }
    if let Some(popup) = &geometry.menu {
        render_menu(program, &theme, popup, frame);
    }
    match program.overlay {
        Some(Overlay::Help) => render_help(program, &theme, area, frame),
        Some(Overlay::About) => render_about(program, &theme, area, frame),
        None => {}
    }
    if matches!(program.prompt, Some(PromptState::ConfirmCloseAll)) {
        render_confirm_dialog(program, &theme, area, frame);
    }
    Some(layout)
}

/// Interaction state of a chrome control from the pointer.
fn button_state(program: &BrowserProgram, target: ChromeTarget, disabled: bool) -> ButtonState {
    let mut state = ButtonState::new();
    state.interaction.hovered = program.pointer.hovered == Some(target);
    state.interaction.pressed =
        program.pointer.pressed == Some(target) && program.pointer.hovered == Some(target);
    state.set_disabled(disabled);
    state
}

/// One toolbar or panel button.
struct ChromeButton<'a> {
    id: &'static str,
    glyph: &'a str,
    rect: Rect,
    target: ChromeTarget,
    disabled: bool,
    background: Color,
}

fn paint_button(program: &BrowserProgram, button: &ChromeButton<'_>, frame: &mut PaintCx<'_, '_>) {
    let state = Cell::new(button_state(program, button.target, button.disabled));
    let rect = button.rect;
    let left = rect.width.saturating_sub(1) / 2;
    let right = rect.width.saturating_sub(1).saturating_sub(left);
    paint_component(
        &ButtonComponent::new(button.id, button.glyph, &state)
            .filled()
            .padding(left, right)
            .styles(program.chrome_theme.buttons_on(button.background)),
        rect,
        frame,
    );
}

/// The close label of a tab: a space and the close glyph.
const fn close_label(icons: &Icons) -> &'static str {
    match icons.close.as_bytes() {
        b"x" => " x",
        [0xef, ..] => " \u{f00d}",
        _ => " ×",
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one strip: tabs, their hover and close states, separators and buttons"
)]
fn render_tab_strip(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    row: Rect,
    strip: &TabStrip,
    frame: &mut PaintCx<'_, '_>,
) {
    let palette = theme.palette;
    frame.fill(LocalRect::terminal(row), " ", theme.strip());
    let active = program.chrome_model().active_tab;
    let title_width = usize::from(strip.title_width());
    let ids = strip
        .slots
        .iter()
        .map(|slot| format!("{}", slot.index))
        .collect::<Vec<_>>();
    let items = strip
        .slots
        .iter()
        .zip(&ids)
        .map(|(slot, id)| {
            let tab = program.tabs.get(slot.index);
            let is_active = active == Some(slot.index);
            let (glyph, glyph_style) = tab_glyph(program, slot.index, is_active);
            let title = program.tab_title(slot.index, title_width);
            // A sleeping tab reads as asleep but stays clickable and hoverable,
            // so it is styled rather than disabled.
            let title = if tab.is_some_and(|tab| tab.sleeping) && !is_active {
                Span::styled(
                    title,
                    Style::new()
                        .fg(palette.faint)
                        .add_modifier(Modifier::ITALIC),
                )
            } else {
                Span::raw(title)
            };
            let label = Line::from_spans([Span::styled(format!("{glyph} "), glyph_style), title]);
            TabItem::rich(id.as_str(), label).closable(true)
        })
        .collect::<Vec<_>>();
    let hovered_tab = match program.pointer.hovered {
        Some(ChromeTarget::Tab(index) | ChromeTarget::TabClose(index)) => Some(index),
        _ => None,
    };
    if let Some(first) = strip.slots.first() {
        let position = |index: Option<usize>| {
            strip
                .slots
                .iter()
                .position(|slot| index == Some(slot.index))
        };
        let mut state = TabBarState::new(position(active));
        // The strip hit-tests the pointer itself; the bar styles the hover.
        state.set_hovered(position(hovered_tab));
        let state = RefCell::new(state);
        let width = strip.tab_width * u16::try_from(strip.slots.len()).unwrap_or(0);
        paint_component(
            &TabBarComponent::new("chrome.tabs", &items, &state)
                .policy(
                    TabBarPolicy::bare()
                        .separator("")
                        .padding(" ", " ")
                        .close_label(close_label(&program.icons)),
                )
                .styles(theme.tab_bar()),
            Rect::new(first.rect.x, row.y, width, 1),
            frame,
        );
    }
    // The close buttons, and separators between inactive tabs.
    for (position, slot) in strip.slots.iter().enumerate() {
        let is_active = active == Some(slot.index);
        let hovered = hovered_tab == Some(slot.index);
        let background = if is_active {
            palette.toolbar
        } else if hovered {
            palette.tab_hover
        } else {
            palette.strip
        };
        let close = Rect::new(slot.close.x + 1, slot.close.y, 1, 1);
        let close_style = if program.pointer.hovered == Some(ChromeTarget::TabClose(slot.index)) {
            Style::new().fg(palette.text).bg(palette.hover)
        } else if is_active || hovered {
            Style::new().fg(palette.muted).bg(background)
        } else {
            Style::new().fg(palette.faint).bg(background)
        };
        frame.restyle(LocalRect::terminal(close), close_style);
        if position > 0 {
            let previous = strip.slots[position - 1].index;
            let quiet = |index: usize| active != Some(index) && hovered_tab != Some(index);
            if quiet(previous) && quiet(slot.index) {
                frame.set_cell(
                    i32::from(slot.rect.x),
                    i64::from(row.y),
                    "│",
                    Style::new().fg(palette.border).bg(palette.strip),
                );
            }
        }
    }
    let more = Style::new().fg(palette.muted).bg(palette.strip);
    if let Some(rect) = strip.more_left {
        frame.write_line_with_fallback_style(
            LocalRect::terminal(rect),
            &Line::raw(format!("{} ", program.icons.more_left)),
            more,
        );
    }
    if let Some(rect) = strip.more_right {
        frame.write_line_with_fallback_style(
            LocalRect::terminal(rect),
            &Line::raw(format!(" {}", program.icons.more_right)),
            more,
        );
    }
    if let Some(rect) = strip.new_tab {
        paint_button(
            program,
            &ChromeButton {
                id: "chrome.new-tab",
                glyph: program.icons.new_tab,
                rect,
                target: ChromeTarget::NewTab,
                disabled: false,
                background: palette.strip,
            },
            frame,
        );
    }
    frame.push_hit(
        HitRegion::new("chrome.strip", row)
            .role(HitRole::Background)
            .pointer_events(false),
    );
}

/// The glyph before a tab's title: a spinner while it loads, else the
/// site's initial or a page kind glyph. Its background is the tab's own
/// (active, hovered or quiet), from the tab bar's styles.
fn tab_glyph(program: &BrowserProgram, index: usize, active: bool) -> (String, Style) {
    let palette = program.chrome_theme.palette;
    if active && program.is_loading() {
        let elapsed = program.loading_since().elapsed().as_millis();
        return (
            program.icons.spinner_frame(elapsed).to_string(),
            Style::new().fg(palette.accent),
        );
    }
    let url = program.tabs.get(index).map_or("", |tab| {
        if tab.active {
            program.header_title_url().1
        } else {
            tab.url.as_str()
        }
    });
    let color = if active {
        palette.accent
    } else {
        palette.muted
    };
    let style = Style::new().fg(color);
    if let Some(initial) = site_initial(url) {
        return (initial.to_string(), style.add_modifier(Modifier::BOLD));
    }
    let glyph = match url_parts(url).security {
        Security::File => program.icons.file,
        _ => program.icons.page,
    };
    (glyph.to_string(), style)
}

fn render_toolbar(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    row: Rect,
    toolbar: &Toolbar,
    frame: &mut PaintCx<'_, '_>,
) {
    let palette = theme.palette;
    let icons = program.icons;
    frame.fill(LocalRect::terminal(row), " ", theme.toolbar());
    let reload = if program.is_loading() {
        icons.stop
    } else {
        icons.reload
    };
    for (id, glyph, rect, target, disabled) in [
        (
            "chrome.back",
            icons.back,
            toolbar.back,
            ChromeTarget::Back,
            !program.can_go_back(),
        ),
        (
            "chrome.forward",
            icons.forward,
            toolbar.forward,
            ChromeTarget::Forward,
            !program.can_go_forward(),
        ),
        (
            "chrome.reload",
            reload,
            toolbar.reload,
            ChromeTarget::Reload,
            false,
        ),
    ] {
        paint_button(
            program,
            &ChromeButton {
                id,
                glyph,
                rect,
                target,
                disabled,
                background: palette.toolbar,
            },
            frame,
        );
    }
    render_omnibox(program, theme, toolbar, frame);
    if let Some(mode) = toolbar.mode {
        render_mode_control(program, theme, mode, frame);
    }
    if let (Some(rect), Some(label)) = (toolbar.engine, program.engine_label()) {
        let style = Style::new().fg(palette.muted).bg(palette.toolbar);
        frame.write_line_with_fallback_style(
            LocalRect::terminal(rect),
            &Line::raw(format!(" {label} ")),
            style,
        );
    }
    paint_button(
        program,
        &ChromeButton {
            id: "chrome.menu",
            glyph: icons.menu,
            rect: toolbar.menu,
            target: ChromeTarget::Menu,
            disabled: false,
            background: if program.menu.is_some() {
                palette.pressed
            } else {
                palette.toolbar
            },
        },
        frame,
    );
}

/// Paint a pill: rounded half-block caps around a filled row.
fn paint_pill(rect: Rect, pill: Color, outside: Color, frame: &mut PaintCx<'_, '_>) {
    if rect.width < 2 {
        return;
    }
    frame.fill(LocalRect::terminal(rect), " ", Style::new().bg(pill));
    let cap = Style::new().fg(pill).bg(outside);
    frame.set_cell(i32::from(rect.x), i64::from(rect.y), "▐", cap);
    frame.set_cell(i32::from(rect.right() - 1), i64::from(rect.y), "▌", cap);
}

fn render_omnibox(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    toolbar: &Toolbar,
    frame: &mut PaintCx<'_, '_>,
) {
    let palette = theme.palette;
    let editing = program.omnibox.editing;
    let hovered = program.pointer.hovered == Some(ChromeTarget::Omnibox);
    let well = if editing {
        palette.omnibox_focus
    } else if hovered {
        palette.tab_hover
    } else {
        palette.omnibox
    };
    paint_pill(toolbar.omnibox, well, palette.toolbar, frame);
    let text = toolbar.omnibox_text;
    if text.width == 0 {
        return;
    }
    let icon_at = |frame: &mut PaintCx<'_, '_>, glyph: &str, color: Color| {
        frame.set_cell(
            i32::from(toolbar.omnibox_icon.x),
            i64::from(toolbar.omnibox_icon.y),
            glyph,
            Style::new().fg(color).bg(well),
        );
    };
    if editing {
        icon_at(frame, program.icons.search, palette.accent);
        paint_line_input(
            &program.omnibox.input,
            &LineInput {
                id: "chrome.omnibox.input",
                rect: text,
                placeholder: "Search or enter address",
                focused: true,
                background: well,
            },
            theme,
            frame,
        );
        return;
    }
    let url = program.header_title_url().1;
    let parts = url_parts(url);
    let (icon, icon_color) = match parts.security {
        Security::Secure => (program.icons.secure, palette.secure),
        Security::Insecure => (program.icons.insecure, palette.warning),
        Security::File => (program.icons.file, palette.muted),
        Security::Other => (program.icons.page, palette.muted),
    };
    icon_at(frame, icon, icon_color);
    let width = usize::from(text.width);
    let host_style = Style::new().fg(palette.text).bg(well);
    let rest_style = Style::new().fg(palette.muted).bg(well);
    let mut spans = Vec::new();
    if url.is_empty() || url == "about:blank" {
        spans.push(Span::styled("Search or enter address", rest_style));
    } else {
        if parts.security == Security::Insecure && width >= 50 {
            spans.push(Span::styled(
                "Not secure",
                Style::new().fg(palette.warning).bg(well),
            ));
            spans.push(Span::styled("  ", rest_style));
        }
        if parts.security == Security::File {
            // A local path: the file name emphasized after its folder, which
            // gives way from the left when the omnibox is narrow.
            let path = chrome_text(parts.host);
            let (folder, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
            let name_width = display_width(name);
            let room = width.saturating_sub(name_width + 1);
            let folder = format!("{folder}/");
            let folder = if display_width(&folder) > room {
                let mut kept = String::new();
                for ch in folder.chars().rev() {
                    if display_width(&kept) + 2 > room {
                        break;
                    }
                    kept.insert(0, ch);
                }
                if kept.is_empty() {
                    kept
                } else {
                    format!("…{kept}")
                }
            } else {
                folder
            };
            spans.push(Span::styled(folder, rest_style));
            spans.push(Span::styled(name.to_string(), host_style));
        } else {
            spans.push(Span::styled(chrome_text(parts.host), host_style));
            // Narrow toolbars show the host alone.
            if width >= 36 {
                spans.push(Span::styled(chrome_text(parts.rest), rest_style));
            }
        }
    }
    let line = Line::from_spans(spans);
    // Truncation ends in an ellipsis.
    let line = line.truncate(width);
    frame.write_line_with_fallback_style(LocalRect::terminal(text), &line, host_style);
}

fn render_mode_control(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    mode: ModeControl,
    frame: &mut PaintCx<'_, '_>,
) {
    let palette = theme.palette;
    let current = program.render_mode;
    match mode {
        ModeControl::Segmented(segments) => {
            for (segment, rect) in segments {
                let selected = segment == current;
                let hovered = program.pointer.hovered == Some(ChromeTarget::Mode(segment));
                let style = if selected {
                    Style::new()
                        .fg(palette.on_accent)
                        .bg(palette.accent)
                        .add_modifier(Modifier::BOLD)
                } else if hovered {
                    Style::new().fg(palette.text).bg(palette.hover)
                } else {
                    Style::new().fg(palette.muted).bg(palette.omnibox)
                };
                frame.write_line_with_fallback_style(
                    LocalRect::terminal(rect),
                    &Line::raw(ModeControl::segment_label(segment)),
                    style,
                );
            }
        }
        ModeControl::Label(rect) => {
            let hovered = program.pointer.hovered == Some(ChromeTarget::ModeCycle);
            let style = Style::new()
                .fg(palette.accent)
                .bg(if hovered {
                    palette.hover
                } else {
                    palette.omnibox
                })
                .add_modifier(Modifier::BOLD);
            let label = ModeControl::segment_label(current).trim();
            let pad = usize::from(rect.width).saturating_sub(display_width(label));
            let left = pad / 2;
            frame.write_line_with_fallback_style(
                LocalRect::terminal(rect),
                &Line::raw(format!(
                    "{}{label}{}",
                    " ".repeat(left),
                    " ".repeat(pad - left)
                )),
                style,
            );
        }
        ModeControl::Glyph(rect) => {
            let glyph = match current {
                crate::RenderMode::Visual => program.icons.visual,
                crate::RenderMode::Reader => program.icons.reader,
                crate::RenderMode::Page => program.icons.page_mode,
            };
            paint_button(
                program,
                &ChromeButton {
                    id: "chrome.mode",
                    glyph,
                    rect,
                    target: ChromeTarget::ModeCycle,
                    disabled: false,
                    background: palette.toolbar,
                },
                frame,
            );
        }
    }
}

/// The thin edge under the toolbar, and the moving pulse while loading.
fn render_edge(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    row: Rect,
    frame: &mut PaintCx<'_, '_>,
) {
    let styles = theme.progress();
    if !program.is_loading() {
        frame.fill(LocalRect::terminal(row), "▔", styles.empty);
        return;
    }
    let elapsed = program.loading_since().elapsed().as_millis();
    // About 60 cells a second, wrapping past the far edge.
    let mut policy = ProgressBarPolicy::bare()
        .symbols("▔", "▔", "▔")
        .pulse_symbol("▀");
    policy.pulse_width = (row.width / 4).max(6);
    // The pulse enters from the left at once and sweeps at about 60 cells a
    // second.
    let offset =
        u16::try_from((elapsed / 16 + u128::from(policy.pulse_width)) % 60_000).unwrap_or(0);
    paint_component(
        &ProgressBarComponent::new("chrome.progress", ProgressBarValue::indeterminate(offset))
            .policy(policy)
            .styles(styles),
        row,
        frame,
    );
}

/// Draw each link-hint label over the start of its target.
fn render_hint_labels(program: &BrowserProgram, body: Rect, frame: &mut PaintCx<'_, '_>) {
    let Some(hints) = &program.hints else {
        return;
    };
    let style = DocumentTheme::terminal().hint_label;
    for hint in &hints.hints {
        if !hint.label.starts_with(&hints.typed) || !body.contains(hint.at) {
            continue;
        }
        let width = u16::try_from(hint.label.len()).unwrap_or(u16::MAX);
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(hint.at.x, hint.at.y, width, 1)),
            &Line::raw(hint.label.to_uppercase()),
            style,
        );
    }
}

/// The status bubble at the body's bottom-left.
fn render_bubble(
    theme: &ChromeTheme,
    rect: Rect,
    text: &str,
    prompt: bool,
    frame: &mut PaintCx<'_, '_>,
) {
    let palette = theme.palette;
    let style = Style::new()
        .fg(if prompt {
            palette.accent
        } else {
            palette.muted
        })
        .bg(palette.raised);
    let inner = usize::from(rect.width.saturating_sub(2));
    let shown = truncate_to_display_width(text, inner);
    frame.fill(LocalRect::terminal(rect), " ", style);
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(
            rect.x + 1,
            rect.y,
            rect.width.saturating_sub(2),
            1,
        )),
        &Line::raw(shown),
        style,
    );
}

/// Text entry for a form control (reader and page modes), floating over the
/// body's last row.
fn render_prompt_bar(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    prompt: &PromptState,
    body: Rect,
    frame: &mut PaintCx<'_, '_>,
) {
    if body.height == 0 {
        return;
    }
    let palette = theme.palette;
    let row = Rect::new(body.x, body.bottom() - 1, body.width, 1);
    frame.fill(LocalRect::terminal(row), " ", theme.raised());
    let label = format!(" {}", prompt.label());
    let label_width = u16::try_from(display_width(&label)).unwrap_or(u16::MAX);
    frame.write_line_with_fallback_style(
        LocalRect::terminal(row),
        &Line::raw(label),
        Style::new()
            .fg(palette.accent)
            .bg(palette.raised)
            .add_modifier(Modifier::BOLD),
    );
    let input = Rect::new(
        row.x + label_width,
        row.y,
        row.width.saturating_sub(label_width + 1),
        1,
    );
    paint_line_input(
        &program.prompt_input,
        &LineInput {
            id: "chrome.prompt.input",
            rect: input,
            placeholder: "",
            focused: true,
            background: palette.raised,
        },
        theme,
        frame,
    );
}

/// Where and how a one-row text input is drawn.
struct LineInput<'a> {
    id: &'static str,
    rect: Rect,
    placeholder: &'a str,
    focused: bool,
    background: Color,
}

/// One row of editable text that scrolls sideways to keep the cursor in
/// view, with its selection, placeholder and cursor.
fn paint_line_input(
    state: &RefCell<TextInputState>,
    input: &LineInput<'_>,
    theme: &ChromeTheme,
    frame: &mut PaintCx<'_, '_>,
) {
    let styles = theme.input(input.background);
    let rect = input.rect;
    if rect.width == 0 {
        return;
    }
    frame.fill(LocalRect::terminal(rect), " ", styles.background);
    let component = TextInputComponent::new(input.id, state, &PROMPT_POLICY)
        .single_line(true)
        .style(styles.text)
        .selection_style(styles.selection)
        .focused(input.focused);
    let component = if input.placeholder.is_empty() {
        component
    } else {
        component.placeholder(input.placeholder, styles.placeholder)
    };
    paint_component(&component, rect, frame);
}

/// A floating panel with a rounded border.
fn paint_panel(theme: &ChromeTheme, rect: Rect, frame: &mut PaintCx<'_, '_>) {
    let panel = Surface::new(Stack::new())
        .background(theme.raised())
        .border(Border::rounded().style(theme.border()));
    paint_component(&panel, rect, frame);
}

fn render_find_bar(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    find: &FindBar,
    frame: &mut PaintCx<'_, '_>,
) {
    let palette = theme.palette;
    paint_panel(theme, find.panel, frame);
    frame.set_cell(
        i32::from(find.panel.x + 1),
        i64::from(find.input.y),
        program.icons.search,
        Style::new()
            .fg(if program.find.focused {
                palette.accent
            } else {
                palette.muted
            })
            .bg(palette.raised),
    );
    paint_line_input(
        &program.find.input,
        &LineInput {
            id: "chrome.find.input",
            rect: find.input,
            placeholder: "Find in page",
            focused: program.find.focused,
            background: palette.raised,
        },
        theme,
        frame,
    );
    let (count, color) = match program.search_position {
        Some((Some(index), total)) => (format!("{}/{total}", index + 1), palette.muted),
        Some((None, _)) if !program.search_query.is_empty() => ("0/0".to_string(), palette.danger),
        _ => (String::new(), palette.muted),
    };
    let pad = usize::from(find.count.width).saturating_sub(display_width(&count) + 1);
    frame.write_line_with_fallback_style(
        LocalRect::terminal(find.count),
        &Line::raw(format!("{}{count} ", " ".repeat(pad))),
        Style::new().fg(color).bg(palette.raised),
    );
    for (id, glyph, rect, target) in [
        (
            "chrome.find.previous",
            program.icons.previous,
            find.previous,
            ChromeTarget::FindPrevious,
        ),
        (
            "chrome.find.next",
            program.icons.next,
            find.next,
            ChromeTarget::FindNext,
        ),
        (
            "chrome.find.close",
            program.icons.close,
            find.close,
            ChromeTarget::FindClose,
        ),
    ] {
        paint_button(
            program,
            &ChromeButton {
                id,
                glyph,
                rect,
                target,
                disabled: false,
                background: palette.raised,
            },
            frame,
        );
    }
}

const fn toast_policy(body: Rect) -> ToastStackPolicy {
    let width = if body.width > 52 {
        46
    } else {
        body.width.saturating_sub(6)
    };
    ToastStackPolicy {
        placement: ToastPlacement::Bottom,
        width,
        max_visible: 3,
        spacing: 1,
        close_button: true,
        mouse: true,
        max_body_lines: 5,
        padding: 1,
        accent_bar: true,
        body: ToastBody::Inert,
    }
}

/// Where toasts stack: the body's bottom-right, above the status bubble row
/// and clear of the scrollbar.
const fn toast_area(program: &BrowserProgram) -> Rect {
    let body = program.layout().body;
    Rect::new(
        body.x + 1,
        body.y + 1,
        body.width.saturating_sub(3),
        body.height.saturating_sub(3),
    )
}

fn toast_items(program: &BrowserProgram) -> Vec<ToastItem<'_>> {
    program
        .toasts
        .iter()
        .map(|toast| {
            let item = ToastItem::new(&toast.id, &toast.title).severity(toast.severity);
            toast.body.as_ref().map_or(item, |body| item.body(body))
        })
        .collect()
}

/// The rectangles of the visible toasts, by index, as painted.
#[must_use]
pub fn toast_rects(program: &BrowserProgram) -> Vec<Option<Rect>> {
    let items = toast_items(program);
    ToastStack::new(&items)
        .policy(toast_policy(program.layout().body))
        .toast_rects(toast_area(program))
}

fn render_toasts(program: &BrowserProgram, theme: &ChromeTheme, frame: &mut PaintCx<'_, '_>) {
    if program.toasts.is_empty() {
        return;
    }
    let items = toast_items(program);
    let area = toast_area(program);
    if area.is_empty() {
        return;
    }
    let state = Cell::new(ToastStackState::default());
    paint_component(
        &ToastStackComponent::new("chrome.toasts", &items, &state)
            .policy(toast_policy(program.layout().body))
            .styles(theme.toasts()),
        area,
        frame,
    );
}

fn render_suggestions(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    popup: &Popup,
    frame: &mut PaintCx<'_, '_>,
) {
    paint_panel(theme, popup.panel, frame);
    let items = program.suggestion_items();
    let mut state = program.omnibox.completion.list_state().get();
    if !program.omnibox.chosen {
        // Before an arrow press the first row is what Enter opens.
        state.set_focused(Some(0));
    }
    frame.with_child(
        i32::from(popup.rows.x),
        i64::from(popup.rows.y),
        LocalRect::new(0, 0, popup.rows.width, popup.rows.height),
        |cx| {
            SelectableList::new(&items).styles(theme.list()).paint(
                Rect::new(0, 0, popup.rows.width, popup.rows.height),
                &state,
                theme.raised(),
                cx,
            );
        },
    );
}

fn render_menu(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    popup: &Popup,
    frame: &mut PaintCx<'_, '_>,
) {
    let Some(state) = &program.menu else {
        return;
    };
    paint_panel(theme, popup.panel, frame);
    let items = program.menu_items();
    let state = state.get();
    frame.with_child(
        i32::from(popup.rows.x),
        i64::from(popup.rows.y),
        LocalRect::new(0, 0, popup.rows.width, popup.rows.height),
        |cx| {
            Menu::new(&items)
                .policy(MenuPolicy::context_menu())
                .styles(theme.list())
                .shortcut_style(Style::new().fg(theme.palette.muted))
                .paint(
                    Rect::new(0, 0, popup.rows.width, popup.rows.height),
                    &state,
                    theme.raised(),
                    cx,
                );
        },
    );
}

/// A centered modal panel with `lines`, sized to them.
fn render_modal(
    theme: &ChromeTheme,
    area: Rect,
    title: &str,
    lines: &[Line],
    frame: &mut PaintCx<'_, '_>,
) {
    let width = lines.iter().map(Line::width).max().unwrap_or(0);
    let width = u16::try_from(width).unwrap_or(u16::MAX).saturating_add(6);
    let height = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(4);
    let size = Size::new(width.min(area.width), height.min(area.height));
    let modal = ModalFrame::new(ModalSizing::fixed(size, Insets::all(0)), theme.modal()).title(
        Line::from_spans([Span::styled(format!(" {title} "), theme.modal().title)]),
    );
    let content = modal.content_area(area);
    paint_component(
        &ModalFrameComponent::new("chrome.modal", modal, Stack::new()),
        area,
        frame,
    );
    for (row, line) in lines.iter().enumerate() {
        let y = content
            .y
            .saturating_add(u16::try_from(row).unwrap_or(u16::MAX));
        if y >= content.bottom() {
            break;
        }
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(content.x, y, content.width, 1)),
            line,
            theme.modal().text,
        );
    }
}

/// The console panel: its title with the keys, and the rows it shows.
fn render_console(program: &BrowserProgram, theme: &ChromeTheme, frame: &mut PaintCx<'_, '_>) {
    let (Some(panel), Some(area)) = (&program.console, program.console_area()) else {
        return;
    };
    let modal = theme.modal();
    let palette = theme.palette;
    frame.fill(LocalRect::terminal(area), " ", modal.background);
    let title = if panel.errors_only {
        " Console · errors"
    } else {
        " Console"
    };
    let keys = if panel.errors_only {
        "e all · c clear · y copy · Esc close "
    } else {
        "e errors · c clear · y copy · Esc close "
    };
    let bar = Style::new().fg(palette.muted).bg(palette.strip);
    let width = usize::from(area.width);
    let gap = width.saturating_sub(display_width(title) + display_width(keys));
    let bar_line = Line::from_spans([
        Span::styled(title, bar.fg(palette.accent).add_modifier(Modifier::BOLD)),
        Span::styled(" ".repeat(gap), bar),
        Span::styled(if gap > 0 { keys } else { "" }, bar),
    ]);
    let title_row = Rect::new(area.x, area.y, area.width, area.height.min(1));
    frame.fill(LocalRect::terminal(title_row), " ", bar);
    frame.write_line_with_fallback_style(LocalRect::terminal(title_row), &bar_line, bar);

    let inner = console_rows_area(area);
    let rows = panel.rows(usize::from(inner.width), usize::from(inner.height));
    let note = match &panel.failure {
        Some(failure) => Some(chrome_text(failure)),
        None if rows.is_empty() => Some("Nothing was logged.".to_string()),
        None => None,
    };
    let lines = note.map_or_else(
        || {
            let line = |row: ConsoleRow| {
                let style = match (row.kind, row.level) {
                    (ConsoleKind::Navigation, _) => modal.text.fg(palette.accent),
                    (_, ConsoleLevel::Error) => modal.text.fg(palette.danger),
                    (_, ConsoleLevel::Warn) => modal.text.fg(palette.warning),
                    (_, ConsoleLevel::Info) => modal.text,
                    (_, ConsoleLevel::Debug) => modal.muted,
                };
                Line::from_spans([Span::styled(row.text, style)])
            };
            rows.into_iter().map(line).collect()
        },
        |note| vec![Line::from_spans([Span::styled(note, modal.muted)])],
    );
    for (y, line) in (inner.y..inner.bottom()).zip(&lines) {
        let row = Rect::new(inner.x, y, inner.width, 1);
        frame.write_line_with_fallback_style(LocalRect::terminal(row), line, modal.text);
    }
}

/// The key reference, in two columns when the terminal is wide enough.
fn render_help(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
) {
    let modal = theme.modal();
    let palette = theme.palette;
    let key_style = Style::new()
        .fg(palette.accent)
        .bg(palette.raised)
        .add_modifier(Modifier::BOLD);
    let reference = program.keymap().reference();
    let keys_of = |keys: &[String]| keys.iter().take(2).cloned().collect::<Vec<_>>().join("  ");
    let columns = reference
        .iter()
        .map(|(group, rows)| {
            let key_width = rows
                .iter()
                .map(|row| display_width(&keys_of(&row.keys)))
                .max()
                .unwrap_or(0)
                .min(22);
            let mut lines = vec![Line::from_spans([Span::styled(group.title(), modal.title)])];
            for row in rows {
                lines.push(Line::from_spans([
                    Span::styled(fit(&keys_of(&row.keys), key_width), key_style),
                    Span::styled("  ", modal.text),
                    Span::styled(row.action.hint_label(), modal.text),
                ]));
            }
            lines.push(Line::raw(""));
            lines
        })
        .collect::<Vec<_>>();
    let column_width = columns.iter().flatten().map(Line::width).max().unwrap_or(0);
    let mut lines = Vec::new();
    if usize::from(area.width) >= column_width * 2 + 12 {
        let half = columns.len().div_ceil(2);
        let left = columns[..half].concat();
        let right = columns[half..].concat();
        for index in 0..left.len().max(right.len()) {
            let mut spans = left
                .get(index)
                .map_or_else(Vec::new, |line| line.spans.clone());
            let pad = column_width + 4 - left.get(index).map_or(0, Line::width);
            spans.push(Span::styled(" ".repeat(pad), modal.text));
            if let Some(line) = right.get(index) {
                spans.extend(line.spans.iter().cloned());
            }
            lines.push(Line::from_spans(spans));
        }
    } else {
        lines = columns.concat();
    }
    while lines.last().is_some_and(|line| line.width() == 0) {
        lines.pop();
    }
    lines.push(Line::raw(""));
    lines.push(Line::from_spans([Span::styled(
        "Esc closes · keys are configurable in [keys]",
        modal.muted,
    )]));
    render_modal(theme, area, "Keyboard shortcuts", &lines, frame);
}

fn render_about(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
) {
    let modal = theme.modal();
    let label_width = program
        .about
        .iter()
        .map(|(label, _)| display_width(label))
        .max()
        .unwrap_or(0);
    let mut lines = vec![
        Line::from_spans([Span::styled(
            "trowser · a terminal web browser",
            modal.text.add_modifier(Modifier::BOLD),
        )]),
        Line::raw(""),
    ];
    for (label, value) in &program.about {
        lines.push(Line::from_spans([
            Span::styled(fit(label, label_width + 2), modal.muted),
            Span::styled(chrome_text(value), modal.text),
        ]));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from_spans([Span::styled(
        "Esc closes · `trowser doctor` reports more",
        modal.muted,
    )]));
    render_modal(theme, area, "About", &lines, frame);
}

fn render_confirm_dialog(
    program: &BrowserProgram,
    theme: &ChromeTheme,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
) {
    let body = [Line::raw("Close every open tab?")];
    let actions = confirm_close_all_actions();
    let dialog = Dialog::new(&body, &actions, theme.modal())
        .title("Close all tabs")
        .sizing(ModalSizing::new(
            Size::new(24, 6),
            Size::new(48, 8),
            Insets::all(1),
        ));
    paint_component(
        &DialogComponent::new(CONFIRM_DIALOG_ID, dialog, &program.confirm_actions),
        area,
        frame,
    );
}

fn paint_component(component: &impl Component, area: Rect, frame: &mut PaintCx<'_, '_>) {
    let layout = component.layout(
        Constraints::tight(Size::new(area.width, area.height)),
        &mut LayoutCx::new(),
    );
    frame.with_child(
        i32::from(area.x),
        i64::from(area.y),
        LocalRect::new(0, 0, area.width, area.height),
        |cx| component.paint(&layout, cx),
    );
}

#[cfg(test)]
#[path = "application_tests.rs"]
mod tests;
