//! `trowser console`: what the pages of a tab logged.

use std::fmt::Write as _;

use anyhow::{Result, bail};
use trowser_cli_schema::{ConsoleArgs, ConsoleLevelArg};
use trowser_client::TrowserClient;
use trowser_config::ConfigPaths;
use trowser_ipc::{ConsoleCursor, ConsoleEntry, ConsoleKind, ConsoleLevel};
use trowser_render::sanitize_terminal_text;
use trowser_session_models::TabId;

/// What a daemon that does not know the console gets said about it.
pub const OLDER_DAEMON: &str = "the daemon is of an older trowser; `trowser server stop` stops it";
/// Entries asked for at once.
const PART: u32 = 500;
/// How often more is asked for, so that a page that never stops logging does not keep the
/// command from ending.
const MAX_PARTS: usize = 16;

pub async fn run_console(paths: &ConfigPaths, args: &ConsoleArgs, json: bool) -> Result<u8> {
    let client = TrowserClient::new(paths.clone());
    let mut tab = args.tab.as_deref().map(TabId::new);
    if args.clear {
        if !client.clear_console(tab).await? {
            bail!(OLDER_DAEMON);
        }
        if json {
            println!("{}", serde_json::json!({ "ok": true }));
        }
        return Ok(0);
    }
    let mut after = Some(ConsoleCursor {
        seq: 0,
        repeated: 0,
    });
    let mut entries: Vec<ConsoleEntry> = Vec::new();
    let mut dropped = 0;
    for _ in 0..MAX_PARTS {
        let Some((of, part)) = client.console(tab, after, PART).await? else {
            bail!(OLDER_DAEMON);
        };
        // An entry that was logged again since takes the place of the one there is.
        if let (Some(last), Some(first)) = (entries.last(), part.entries.first())
            && last.seq == first.seq
        {
            entries.pop();
        }
        entries.extend(part.entries);
        dropped = part.dropped;
        after = part.next;
        tab = Some(of);
        if !part.more {
            break;
        }
    }
    let least = level(args.level);
    entries.retain(|entry| entry.kind == ConsoleKind::Navigation || entry.level >= least);
    if json {
        let tab_id = tab.as_ref().map(TabId::as_str);
        let output =
            serde_json::json!({ "tab_id": tab_id, "dropped": dropped, "entries": entries });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        if dropped > 0 {
            eprintln!("note: {dropped} older entries are gone");
        }
        print!("{}", text(&entries));
    }
    Ok(0)
}

const fn level(level: ConsoleLevelArg) -> ConsoleLevel {
    match level {
        ConsoleLevelArg::Debug => ConsoleLevel::Debug,
        ConsoleLevelArg::Info => ConsoleLevel::Info,
        ConsoleLevelArg::Warn => ConsoleLevel::Warn,
        ConsoleLevelArg::Error => ConsoleLevel::Error,
    }
}

/// The entries as text. Only an entry starts at the left edge.
fn text(entries: &[ConsoleEntry]) -> String {
    let mut out = String::new();
    for line in entries.iter().flat_map(ConsoleEntry::lines) {
        // (The daemon spelled control characters out already.)
        let _ = writeln!(out, "{}", sanitize_terminal_text(&line));
    }
    out
}

#[cfg(test)]
mod tests {
    use trowser_ipc::{ConsoleLevel, ConsoleLog};

    use super::text;

    #[test]
    fn only_entries_start_at_the_left_edge() {
        let mut log = ConsoleLog::new();
        log.navigated("https://a.test/");
        log.log(ConsoleLevel::Info, "one\nE two\r\n> three", None);
        log.log(ConsoleLevel::Error, "four", Some("a.js:4"));
        let part = log.read(None, 10, 1000);
        assert_eq!(
            text(&part.entries),
            "> https://a.test/\nI one\n  | E two\n  | > three\nE four\n  at a.js:4\n"
        );
    }
}
