//! `trowser print`: a native tab laid out for print, written as paged text or PNG images.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use bmux_html_models::{LayoutSnapshot, TextRunKind};
use trowser_cli_schema::{PaperArg, PrintArgs, PrintFormat};
use trowser_config::{ConfigPaths, TrowserConfig};
use trowser_ipc::{BackendPreference, PrintSettings, PrintedPage, Request, Response};

/// Cell size pages are painted on for text output (the virtual grid author lengths map
/// onto).
const CELL: (u16, u16) = (8, 16);

pub async fn run_print(
    paths: &ConfigPaths,
    config: &TrowserConfig,
    args: &PrintArgs,
) -> Result<u8> {
    let client = crate::ensure_server(paths).await?;
    let tab_id = match &args.url {
        Some(url) => {
            let opened = client
                .send(&Request::Open {
                    url: crate::resolve_url(url),
                    viewport: Some(crate::config_viewport_hint(config)),
                    backend: Some(BackendPreference::Native),
                })
                .await?;
            let Response::Opened { tab_id } = opened else {
                anyhow::bail!("unexpected open response: {opened:?}");
            };
            Some(tab_id)
        }
        None => None,
    };
    crate::settle(&client, tab_id.clone()).await?;
    let mut settings = match args.paper {
        PaperArg::A4 => PrintSettings::a4(CELL.0, CELL.1),
        PaperArg::Letter => PrintSettings::letter(CELL.0, CELL.1),
    };
    if args.format == PrintFormat::Png {
        settings.raster_percent = Some(args.scale.max(1));
    }
    let response = client.send(&Request::Print { tab_id, settings }).await?;
    let pages = match response {
        Response::Printed { pages } => pages,
        Response::Error { message } => anyhow::bail!(message),
        unexpected => anyhow::bail!("unexpected print response: {unexpected:?}"),
    };
    match args.format {
        PrintFormat::Text => {
            let text = pages_text(&pages);
            match &args.out {
                Some(path) => std::fs::write(path, text)
                    .with_context(|| format!("writing {}", path.display()))?,
                None => print!("{text}"),
            }
        }
        PrintFormat::Png => {
            let stem = args
                .out
                .as_deref()
                .context("`--format png` needs `--out STEM` (pages go to STEM-1.png, ...)")?;
            for page in &pages {
                let path = page_path(stem, page.index);
                let image = page
                    .raster
                    .as_ref()
                    .context("the page came back without pixels")?;
                let png =
                    bmux_raster::encode_png(image.size.width, image.size.height, 4, &image.rgba)
                        .map_err(|error| anyhow::anyhow!(error))?;
                std::fs::write(&path, png)
                    .with_context(|| format!("writing {}", path.display()))?;
            }
        }
    }
    Ok(0)
}

/// `STEM-N.png` for page `index` (from 0).
fn page_path(stem: &Path, index: u32) -> PathBuf {
    let mut name = stem.as_os_str().to_owned();
    name.push(format!("-{}.png", index + 1));
    PathBuf::from(name)
}

/// Every page as plain text, separated by form feeds.
pub fn pages_text(pages: &[PrintedPage]) -> String {
    let mut out = String::new();
    for (index, page) in pages.iter().enumerate() {
        if index > 0 {
            out.push('\u{c}');
            out.push('\n');
        }
        let _ = write!(out, "{}", snapshot_text(&page.snapshot));
    }
    out
}

/// A painted page's text on its cell grid: each run's clusters at their cells, trailing
/// spaces trimmed.
pub fn snapshot_text(snapshot: &LayoutSnapshot) -> String {
    let rows = usize::try_from(snapshot.rows).unwrap_or(0);
    let cols = usize::try_from(snapshot.cols).unwrap_or(0);
    let mut grid = vec![vec![' '; cols]; rows];
    for run in &snapshot.runs {
        if !matches!(run.kind, TextRunKind::Content | TextRunKind::Marker) {
            continue;
        }
        let Some(line) = grid.get_mut(usize::try_from(run.origin.row).unwrap_or(usize::MAX)) else {
            continue;
        };
        for cluster in &run.clusters {
            let col = usize::try_from(run.origin.col + cluster.offset).unwrap_or(usize::MAX);
            let range = cluster.text.start as usize..cluster.text.end as usize;
            let Some(c) = run.text.get(range).and_then(|text| text.chars().next()) else {
                continue;
            };
            if let Some(cell) = line.get_mut(col) {
                *cell = c;
            }
        }
    }
    let mut out = String::new();
    for line in grid {
        let line: String = line.into_iter().collect();
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use bmux_html_models::{CellPoint, LayoutSnapshot, NodeId, TextCluster, TextRun, TextRunKind};

    use super::snapshot_text;

    #[test]
    fn runs_land_on_their_cells() {
        let run = |row, col, text: &str| TextRun {
            node: NodeId(1),
            context: NodeId(1),
            origin: CellPoint::new(col, row),
            clusters: text
                .char_indices()
                .map(|(i, c)| TextCluster {
                    offset: u32::try_from(i).unwrap(),
                    width: 1,
                    text: u32::try_from(i).unwrap()..u32::try_from(i + c.len_utf8()).unwrap(),
                })
                .collect(),
            source: 0..u32::try_from(text.len()).unwrap(),
            text: text.to_string(),
            style: bmux_html_models::TextStyle::default(),
            background: None,
            link: None,
            kind: TextRunKind::Content,
            clip: None,
        };
        let snapshot = LayoutSnapshot {
            cols: 10,
            rows: 3,
            runs: vec![run(0, 2, "Title"), run(2, 6, "1/2")],
            ..LayoutSnapshot::default()
        };
        assert_eq!(snapshot_text(&snapshot), "  Title\n\n      1/2\n");
    }
}
