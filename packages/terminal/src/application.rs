//! BMUX frame composition for the interactive trowser application.

use std::cell::RefCell;

use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::geometry::{Insets, Rect, Size};
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::display_width;
use bmux_tui_components::dialog::{Dialog, DialogComponent};
use bmux_tui_components::key_hint_bar::{KeyHint, KeyHintBarComponent, KeyHintBarPolicy};
use bmux_tui_components::modal_frame::{ModalSizing, ModalTheme};
use bmux_tui_components::status_bar::{
    StatusBarComponent, StatusBarPolicy, StatusBarStyles, StatusSegment, StatusSeverity,
};
use bmux_tui_components::tab_bar::{TabBarComponent, TabBarPolicy, TabBarState, TabItem};
use bmux_tui_components::text_input_box::{TextInputBoxComponent, TextInputBoxPolicy};

use crate::layout::BrowserLayout;
use crate::runtime::{
    BrowserProgram, CONFIRM_DIALOG_ID, PROMPT_POLICY, PromptState, confirm_close_all_actions,
};
use crate::theme::DocumentTheme;
use crate::visual::VisualScrollTracker;

/// Retained component state used while rendering the interactive application.
#[derive(Default)]
pub struct BrowserApplicationRenderer {
    tabs: TabBarState,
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
        let layout = render_browser_frame(program, &mut self.tabs, frame);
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
/// The application surface has a one-row header, a tab row when several
/// tabs are open, the document (a BMUX virtual list with its own
/// scrollbar), an optional key hint row, and a one-row status/prompt line
/// (see [`BrowserLayout`]).
///
/// Returns the layout painted, or `None` when the frame has no area.
pub fn render_browser_frame(
    program: &BrowserProgram,
    tab_state: &mut TabBarState,
    frame: &mut PaintCx<'_, '_>,
) -> Option<BrowserLayout> {
    let area = frame.clip();
    frame.fill(LocalRect::terminal(area), " ", Style::new());
    if area.is_empty() {
        return None;
    }

    let layout = BrowserLayout::new(area, program.shows_tab_bar(), program.show_help);
    render_header(program, layout.header, frame);

    if let Some(tabs_area) = layout.tabs {
        let items = program
            .tabs
            .iter()
            .map(|tab| {
                let label = if tab.title.is_empty() {
                    tab.url.as_str()
                } else {
                    tab.title.as_str()
                };
                TabItem::new(tab.id.as_str(), label).disabled(tab.sleeping)
            })
            .collect::<Vec<_>>();
        tab_state.set_selected(program.tabs.iter().position(|tab| tab.active));
        let state = RefCell::new(std::mem::take(tab_state));
        paint_component(
            &TabBarComponent::new("chrome.tabs", &items, &state)
                .policy(TabBarPolicy::interactive()),
            tabs_area,
            frame,
        );
        *tab_state = state.into_inner();
    }

    program.paint_document(frame, layout.body);
    render_hint_labels(program, layout.body, frame);
    if let Some(hints) = layout.hints {
        render_key_hints(program, hints, frame);
    }

    render_status(program, layout.status, frame);

    if matches!(program.prompt, Some(PromptState::ConfirmCloseAll)) {
        render_confirm_dialog(program, area, frame);
    }
    Some(layout)
}

/// Title on the left; host and render mode on the right.
fn render_header(program: &BrowserProgram, header: Rect, frame: &mut PaintCx<'_, '_>) {
    let base = Style::new().fg(Color::Black).bg(Color::Cyan);
    let (page_title, page_url) = program.header_title_url();
    let title = if page_title.is_empty() {
        page_url
    } else {
        page_title
    };
    let right = format!(" {} · {} ", host_of(page_url), program.render_mode.label());
    frame.write_line_with_fallback_style(
        LocalRect::terminal(header),
        &Line::from_spans([Span::styled(
            format!(" {title}"),
            Style::new().add_modifier(Modifier::BOLD),
        )]),
        base,
    );
    let right_width = u16::try_from(display_width(&right)).unwrap_or(u16::MAX);
    let title_width = u16::try_from(display_width(title)).unwrap_or(u16::MAX);
    if header.width > right_width.saturating_add(title_width).saturating_add(2) {
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(
                header.right().saturating_sub(right_width),
                header.y,
                right_width,
                1,
            )),
            &Line::raw(right),
            base,
        );
    }
    frame.push_hit(
        HitRegion::new("chrome.header", header)
            .role(HitRole::Background)
            .pointer_events(false),
    );
}

fn host_of(url: &str) -> &str {
    if url.starts_with("file://") {
        return "local file";
    }
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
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

fn render_key_hints(program: &BrowserProgram, area: Rect, frame: &mut PaintCx<'_, '_>) {
    let hints = program
        .key_hints()
        .iter()
        .map(|(key, label)| KeyHint::new(key, label))
        .collect::<Vec<_>>();
    paint_component(
        &KeyHintBarComponent::new("chrome.hints", &hints).policy(KeyHintBarPolicy::compact()),
        area,
        frame,
    );
}

fn render_confirm_dialog(program: &BrowserProgram, area: Rect, frame: &mut PaintCx<'_, '_>) {
    let body = [Line::raw("Close every open tab?")];
    let actions = confirm_close_all_actions();
    let dialog = Dialog::new(&body, &actions, ModalTheme::dark(Color::Cyan))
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

fn render_status(program: &BrowserProgram, status: Rect, frame: &mut PaintCx<'_, '_>) {
    if let Some(prompt) = &program.prompt {
        frame.write_line(
            LocalRect::terminal(status),
            &Line::from_spans([Span::styled(prompt.label(), Style::new().fg(Color::Yellow))]),
        );
        let label_width = u16::try_from(display_width(prompt.label())).unwrap_or(u16::MAX);
        let input_area = Rect::new(
            status.x.saturating_add(label_width),
            status.y,
            status.width.saturating_sub(label_width),
            1,
        );
        if prompt.is_editable() {
            paint_component(
                &TextInputBoxComponent::new("chrome.status", PROMPT_POLICY, &program.prompt_input)
                    .policy(TextInputBoxPolicy::bare().focused(true)),
                input_area,
                frame,
            );
        }
    } else {
        let severity = if program.loading {
            StatusSeverity::Warning
        } else {
            StatusSeverity::Default
        };
        let mut loading_text = String::new();
        let left_text = status_text(program, &mut loading_text);
        let left = [StatusSegment::new(left_text).severity(severity)];
        let right = [StatusSegment::new(&program.tab_status).severity(StatusSeverity::Muted)];
        paint_component(
            &StatusBarComponent::new("chrome.status")
                .left(&left)
                .right(&right)
                .policy(StatusBarPolicy {
                    separator: " · ",
                    background: true,
                    truncate: true,
                })
                .styles(StatusBarStyles::default()),
            status,
            frame,
        );
    }
    if program.prompt.is_none() {
        frame.push_hit(
            HitRegion::new("chrome.status", status)
                .role(HitRole::Background)
                .pointer_events(false),
        );
    }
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

/// Loading spinner and status, or the focused link's URL when idle.
fn status_text<'a>(program: &'a BrowserProgram, loading_text: &'a mut String) -> &'a str {
    if !program.loading {
        if program.status.is_empty()
            && let Some(url) = program.focused_url()
        {
            return url;
        }
        return program.status.as_str();
    }
    let label = if program.status.is_empty() {
        "loading"
    } else {
        program.status.as_str()
    };
    let frame = program.spinner.frame(program.loading_started.elapsed());
    *loading_text = format!("{frame} {label}");
    loading_text.as_str()
}

#[cfg(test)]
mod tests {
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Point, Rect, Size};
    use bmux_tui::paint::PaintCx;
    use trowser_render::{Block, BlockId, BlockKind, SemanticPage, TextRun};

    use super::{BrowserApplicationRenderer, host_of};
    use crate::runtime::{BrowserProgram, PromptState};

    fn page() -> SemanticPage {
        SemanticPage {
            url: "https://example.com/docs".to_string(),
            title: "Docs".to_string(),
            blocks: vec![Block::new(
                BlockId(1),
                BlockKind::Paragraph {
                    runs: vec![
                        TextRun::plain("Read "),
                        TextRun::link("more", "https://e/m"),
                    ],
                },
            )],
            ..SemanticPage::default()
        }
    }

    fn render(program: &mut BrowserProgram) -> (Vec<String>, bmux_tui::hit::HitMap) {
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
        // Rows without the last column, where the document's scrollbar sits.
        let rows = (0..size.height)
            .map(|y| {
                (0..size.width - 1)
                    .filter_map(|x| buffer.get(Point::new(x, y)))
                    .map(|cell| cell.symbol.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        (rows, hits)
    }

    #[test]
    fn composes_header_document_and_status() {
        let mut program = BrowserProgram::new(page(), Size::new(40, 5));
        program.set_render_mode_preference(crate::RenderMode::Reader);
        let (rows, hits) = render(&mut program);
        assert!(rows[0].starts_with(" Docs"), "{rows:?}");
        assert!(rows[0].ends_with("example.com · reader"), "{rows:?}");
        assert!(rows[0].contains("Docs"), "{rows:?}");
        assert_eq!(rows[1], "Read more");
        let ids = hits
            .regions()
            .iter()
            .map(|region| region.id.as_str().to_owned())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"browser.link.1".to_string()), "{ids:?}");
        assert!(ids.contains(&"chrome.status".to_string()), "{ids:?}");
    }

    #[test]
    fn hint_mode_draws_labels_over_targets() {
        let mut program = BrowserProgram::new(page(), Size::new(40, 5));
        program.set_render_mode_preference(crate::RenderMode::Reader);
        render(&mut program);
        bmux_tui_runtime::Program::update(
            &mut program,
            bmux_tui_runtime::RuntimeEvent::Terminal(bmux_tui::event::Event::Key(
                bmux_keyboard::KeyStroke::simple(bmux_keyboard::KeyCode::Char('f')),
            )),
        )
        .unwrap();
        let (rows, _) = render(&mut program);
        assert_eq!(rows[1], "Read Aore");
    }

    #[test]
    fn prompt_replaces_status_line() {
        let mut program = BrowserProgram::new(page(), Size::new(40, 5));
        program.set_render_mode_preference(crate::RenderMode::Reader);
        program.prompt = Some(PromptState::Search);
        let (rows, _) = render(&mut program);
        assert!(rows[4].starts_with("Search:"), "{rows:?}");
    }

    #[test]
    fn host_of_strips_scheme_and_path() {
        assert_eq!(
            host_of("https://en.wikipedia.org/wiki/X"),
            "en.wikipedia.org"
        );
        assert_eq!(host_of("about:blank"), "about:blank");
        assert_eq!(host_of("file:///tmp/a.html"), "local file");
    }
}
