# trowser

`trowser` is an experimental Rust terminal web browser.

The goal is a daemon-backed terminal browser that uses real browser engines for web compatibility while rendering readable terminal-native output first.

## MVP direction

- Daemon + terminal client architecture.
- Chromium/CDP backend first.
- Backend-agnostic shared browser model.
- Semantic/accessibility rendering before pixel rendering.
- Kitty/Sixel/iTerm2 images as optional enhancements with text fallback.
- macOS and Linux first, Windows best effort.

## Current status

Initial workspace scaffold plus a daemon/client IPC vertical slice, Chromium/CDP semantic extraction, and a BMUX-backed interactive terminal client:

```bash
# Open the interactive browser (the daemon is started automatically when needed)
cargo run -p trowser_cli -- interactive

# Open a URL directly in the interactive browser
cargo run -p trowser_cli -- open https://example.com

# Start the daemon explicitly in the foreground
cargo run -p trowser_cli -- server start --foreground

# In another terminal, query the daemon
cargo run -p trowser_cli -- status

# Stop the daemon
cargo run -p trowser_cli -- server stop
```

```bash
# Print a page as text (links are numbered for `trowser follow <n>`), or its page model as JSON
cargo run -p trowser_cli -- open --non-interactive https://example.com
cargo run -p trowser_cli -- --json open --non-interactive ./page.html
```

The interactive client uses `bmux_tui_runtime` for input, command scheduling, redraw, resize, and shutdown. Pages are extracted as keyed blocks (headings, paragraphs with inline links, lists, quotes, code, tables, images, media, form controls, disclosures) and shown in a BMUX `VirtualListComponent`: text wraps in BMUX `TextBlock`s, headings pin as sticky section headers, and the view keeps its place across resizes and background re-extraction. BMUX owns terminal capability detection, Kitty/Sixel/iTerm2 encoding, image reconciliation, cleanup, and the terminal lifecycle. Hosts without graphics get a one-line image label instead.

Two render modes, cycled with `m`:

- **reader** (default): the main content, without navigation, header, footer and sidebars;
- **page**: everything, with each run of page chrome collapsed into one line that `Enter` or a click expands.

Default keys (override them in the `[keys]` table of the config file):

| Key | Action |
| --- | --- |
| `j`/`k`, `↓`/`↑`, `PgDn`/`PgUp`, `Space`, `g`/`G` | scroll |
| `Tab`/`Shift-Tab` | focus the next/previous link or control (its URL shows in the status line) |
| `Enter` | activate the focused link or control |
| `f` | label the visible links and controls; type a label to activate it |
| `/`, `n`/`N` | search the page; matches are marked on the scrollbar |
| `o` | open a URL |
| `b`/`←`, `Shift-F`/`→`, `r` | back, forward, reload |
| `K`/`J` or `]`/`[` | next/previous tab |
| `x`, `X` | close the tab, close all tabs |
| `m` | switch render mode |
| `?` | show key hints |
| `q` | quit |

`doctor` reports BMUX terminal image capabilities and looks for a Chromium-compatible binary. CDP extraction currently launches a short-lived Chromium instance per navigation and uses DOM-based semantic extraction; accessibility-tree extraction and persistent browser process reuse are next.

## Development

```bash
clippier fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

Rendering is checked two ways:

- `packages/terminal/tests/fixtures.rs` renders the page models in `tests/fixtures/pages/*.json` (captured from the HTML fixtures beside them) and compares them with the `*.reader.txt`/`*.page.txt` snapshots. `TROWSER_UPDATE_SNAPSHOTS=1 cargo test -p trowser_terminal --test fixtures` accepts new output.
- `tests/drive/*.drive` drive the real interactive browser with [`bmux drive`](https://github.com/BSteffaniak/bmux/blob/master/docs/agent-driving.md) and fail on wrong screens or a terminal left in a bad state. After `cargo build --release`, from the repository root: `rm -rf /tmp/trowser-drive && bmux drive run tests/drive/article.drive --size 100x30,60x20` (the scripts share an isolated profile in `/tmp/trowser-drive`; clearing it keeps tabs from earlier runs out of the way).

See `AGENTS.md` for architecture and validation rules.
