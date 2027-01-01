# trowser

`trowser` is an experimental Rust terminal web browser.

The goal is a daemon-backed terminal browser that uses real browser engines for web compatibility while rendering readable terminal-native output first.

## MVP direction

- Daemon + terminal client architecture.
- trowser's own native engine (`bmux_html`) by default, with Chromium/CDP as
  the fallback and an explicit choice.
- Backend-agnostic shared browser model.
- Semantic/accessibility rendering before pixel rendering.
- Kitty/Sixel/iTerm2 images as optional enhancements with text fallback.
- macOS and Linux first, Windows best effort.

## Current status

A daemon/client IPC vertical slice, the native engine and Chromium/CDP as backends with semantic extraction from both, and a BMUX-backed interactive terminal client:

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

# Print a page (native backend) as paged text, separated by form feeds, or as one PNG
# per page: `@media print` styles, `@page` sizes, margins and margin boxes, page breaks
cargo run -p trowser_cli -- print ./page.html --paper letter > page.txt
cargo run -p trowser_cli -- print ./page.html --format png --out page --scale 150
```

Both commands let the page settle first: work due within 100 ms of the
load or of the work before it (timers, animation frames, so a React app's first render) runs,
for about a second at most and not at all when nothing is due. A page that never stops changing
is read as it is then, with a note on standard error. Requests a page makes meanwhile are
waited for, for ten seconds at most, and do not count towards the second; on the native backend
a response that a script reads piece by piece is not, as it may have no end. On Chromium, which
does not say what is due, a page with scripts is watched for those 100 ms instead. A redirect a page's timer asks for is not
followed on the native backend: the page that asks for it is printed.

### Native backend

Tabs run on trowser's own engine by default: `bmux_html`'s owned native engine
(`HtmlEngine::native()`: `bmux_html_parser`, `bmux_dom`, `bmux_css`,
`bmux_text`, `bmux_layout`; see [`docs/engine-plan.md`](docs/engine-plan.md)),
hosted in the daemon without a browser process. The CLI builds it by default
(features `native` and `native-scripts` for page scripts on the owned
`bmux_js` engine; `native-scripts-quickjs` instead of `native-scripts` runs
them on QuickJS, the fallback until it is removed; `native-images` adds SVG
images and inline SVG; `native-http3`, also built by default, adds
HTTP/3, which `http3 = false` under `[network]` turns off; `trowser doctor` names the script engine).

A page is shown as soon as some of it can be, while the rest of its HTML, its scripts and its
images still come. If the connection breaks off, what came stays, and `trowser console` says so.

The backend is chosen per
command with `--backend auto|native|cdp` or in the config file:

- `auto` (default): local files always use the native engine; `http(s)` pages
  use it unless `[browser.sites]` sends the site to Chromium. When the native
  engine fails to load a page, times out, or finds no content in it (a page that
  needs features it lacks), the tab reopens on Chromium (`native_fallback`). A
  page that is empty when it loads first gets up to a second to render something
  from its scripts, as many client-rendered sites do; other pages never wait.
  When Chromium cannot show such an empty page either, it stays on the native
  engine with a notice that says why; reloading it (`r`, `trowser reload`) tries
  Chromium again. A Chromium that sends no requests, as with a locked keyring, is
  recognized in six seconds and pages stop moving there by themselves; a
  reload starts a new one, so unlocking the keyring needs no new daemon.
  Builds without the native engine use Chromium for everything but local files.
- `native` and `cdp` force a backend and never fall back.

URLs typed without a scheme (`example.com/docs`) get `https://`.

```bash
cargo run -p trowser_cli -- --backend native open --non-interactive ./page.html
```

```toml
[browser]
backend = "auto"       # auto (default), native, or cdp
native_fallback = true # auto: reopen on Chromium when the native engine fails
isolation = "thread"   # native tabs: one document worker thread per tab
native_scripts = true

[network]              # limits for native-backend fetches
max_redirects = 10
timeout_secs = 30
script_request_timeout_secs = 300 # until the response to a page's fetch() begins; pages can ask for less
connect_timeout_secs = 10
max_response_bytes = 16777216
http3 = true                  # HTTP/3 (over UDP) with servers that announce it; false: HTTP/2 at most
block_private_networks = true # keep page scripts out of your computer and network (below); false: allow all
private_network_sites = []    # sites whose scripts may, such as ["example.com"], with the hosts under them

[resources]            # bounds on the pages of native tabs
script_memory_mb = 256 # heap per document; a page over it stops scripting, keeps its render; 0: no limit
page_memory_mb = 256   # memory of a page outside its script heap (below); 0: no limit
script_turn_ms = 10000 # CPU per script turn; an unresponsive script is interrupted
script_code_cache_mb = 192 # compiled scripts shared by all tabs (bmux_js); 0 turns it off
http_cache_mb = 64        # downloads of native pages, in memory, kept apart by site; 0 turns it off
http_disk_cache_mb = 320  # the same in files, for the next start; 0: in memory only
kept_pages = 4            # pages kept for Back and Forward, each as large as an open one; 0: load again
```

Scripts of pages from the internet cannot ask programs on your computer
(localhost) or devices in your local network, such as your router, and scripts of
pages from your local network cannot ask programs on your computer. Pages from
localhost and files can ask everything. This is for `fetch()`, `XMLHttpRequest`,
beacons, `EventSource` and `WebSocket` in the native engine; images, frames, links and forms
are not covered, and through a proxy only addresses and `localhost` are, as the
proxy looks names up. trowser tells you once per page when it blocked something.
To allow a page, add its host to `private_network_sites` under `[network]`;
`block_private_networks = false` turns the rule off. Chromium tabs follow
Chromium's own rules.

`profile` under `[browser]` names the profile (`default` unless set); `temporary`
and `private` keep nothing.

What a kept profile stores, all of it readable by your user account only (on
Unix), in the directories that `trowser paths` prints:

- The native engine's cookies (`profiles/<name>/cookies.json` in the state
  directory) and the open tabs of the session, as plain text.
- What the native engine's pages downloaded (stylesheets, scripts, images), as far
  as servers allow it, in `profiles/<name>/http-cache` in the state directory. The
  files name the sites you visited. They can be deleted while no daemon runs, and
  `http_disk_cache_mb = 0` keeps none.
- Which of those sites speak HTTP/3 (`profiles/<name>/http3.json` in the state
  directory), so that the next start connects to them faster. Kept under the
  same terms.
- What pages keep in `localStorage` (`profiles/<name>/local-storage` in the state
  directory), one plain-text file for each site, which says whose it is. They can
  be deleted while no daemon runs. (`sessionStorage` lasts as long as its tab, in
  memory.)
- Chromium's profile (`profiles/<name>` in the data directory), whose cookies
  Chromium encrypts. In a profile that trowser creates it does so with a fixed
  key that is no secret (`--password-store=basic`, recorded in the profile's
  file `trowser-password-store`), so what protects them is that others cannot
  read the directory. Any program you run can, as with the native engine's.
- A Chromium profile that is older than that, or that you put there yourself,
  goes on with the key from the desktop's keyring: started without it, Chromium
  would delete those cookies. While the keyring is locked, such a profile loads
  no page. Unlock it, or use a new or a temporary profile.

Directories that existed before keep the access they have.

The daemon's socket is in the runtime directory: `TROWSER_RUNTIME_DIR`, else
`trowser` in `XDG_RUNTIME_DIR`, both used as they are. Without either it is
`trowser-<uid>` among the temporary files (`/tmp`), where others could have put
something of that name: trowser creates it for you only, and refuses one that is
a symbolic link, belongs to someone else or lets others in. Earlier versions
used `/tmp/trowser` there. If a daemon of theirs still runs, `trowser status`
says so, `trowser server stop` stops it, and no second one starts beside it.

`trowser server stop` only ever stops the daemon of its own runtime directory;
for another one, name that with `TROWSER_RUNTIME_DIR` or `--runtime`.

`page_memory_mb` counts what a page and its frames hold besides the script heap: elements,
attributes and text, canvases, decoded images and blobs. Layout and computed styles, which
follow from those, are not counted, so the daemon can take more than the bound for such a page.
A page that passes it has its scripts stopped, and markup past it is left out. What it showed
stays on screen and its links, scrolling and tab still work, but nothing its scripts would do
happens until it is loaded again. A notice says that its scripts were stopped, as it does for
the two script bounds (QuickJS builds end only the script that fills its heap, without one);
with page scripts off, a page that is cut off has none. Other tabs are not affected.
The documents of large articles take 9 to 29 MiB, without their images.

Per-site overrides for `auto` (a host also matches its subdomains; the most
specific entry wins):

```toml
[browser.sites]
"app.example.com" = "cdp"     # needs features the native engine lacks
"docs.example.com" = "native"
```

The interactive client uses `bmux_tui_runtime` for input, command scheduling, redraw, resize, and shutdown. Pages are extracted as keyed blocks (headings, paragraphs with inline links, lists, quotes, code, tables, images, media, form controls, disclosures) and shown in a BMUX `VirtualListComponent`: text wraps in BMUX `TextBlock`s, headings pin as sticky section headers, and the view keeps its place across resizes and background re-extraction. BMUX owns terminal capability detection, Kitty/Sixel/iTerm2 encoding, image reconciliation, cleanup, and the terminal lifecycle. Hosts without graphics get a one-line image label instead.

Three render modes, cycled with `m`:

- **reader**: the main content, without navigation, header, footer and sidebars;
- **page**: everything, with each run of page chrome collapsed into one line that `Enter` or a click expands;
- **visual** (the default; native tabs): the page as the native engine lays it out on the terminal grid (boxes, borders, tables, form controls, colors), painted from its cell layout with `bmux_html_view`. The daemon owns the document and sends the layout as band-level deltas (only row bands that paint differently are resent). Images (and SVG with `native-images`) in view are drawn by the engine in the daemon and sent with a content hash, once: the client asks for the islands it shows and lists the hashes it holds, and BMUX paints them with Kitty, Sixel or iTerm2 graphics; without graphics they show their alt text or a labelled box. Scrolling is local on plain pages, which hear of it as they would in any browser (`scroll` events, `scrollY`, `IntersectionObserver`, so that what loads once it comes into view does) and can scroll the view themselves (`scrollTo`); reader mode and non-interactive output read all of a page, so all of it counts as in view there; a page that scrolls parts of itself (a docs site whose `html` and `body` are 100% tall and whose sidebar and main column are `overflow: auto`) gets the keys and the wheel instead: the engine scrolls the container in the focused element's scroll chain (or the main column; the wheel scrolls the container under the pointer) and sends back what it could not take for the view, `g`/`G` go to the main column's ends, and those containers get slim scrollbars; `/` searches the laid-out text with the engine (matches are highlighted and marked on the scrollbar, `n`/`N` select the next or previous one); `Tab`/`Shift-Tab` move through the page's focus targets, `f` labels the links and focus targets in view, `Enter` activates, a focused text field takes keys and pastes until `Esc`, and clicks go to the document (links, buttons, checkboxes, disclosures, script handlers, and forms: GET, and POST url-encoded, multipart or text/plain through the native fetcher with redirects and a history entry; file inputs are not sent). While a page is shown in visual mode its timers and animation frames keep running: the daemon ticks the active tab when they are due (at most about 30 times a second) and the client asks for a frame when they are (at most 10 a second; unchanged bands are not resent). Background tabs and tabs shown in reader or page mode are paused, so idle tabs cost no CPU. Leaving visual mode refreshes the reader view with the edited document. CDP tabs stay in reader mode.

### The browser window

The interactive client looks and works like a desktop browser:

- **Tab strip** (top row): every tab with a site initial (or a file or page glyph), its title and a close button; a spinner replaces the initial while the tab loads, sleeping tabs are dimmed, and the active tab shares the toolbar's surface. Click a tab to switch, click `×` or middle-click to close, click `+` for a new tab, and turn the wheel over the strip to move between tabs. When tabs do not fit they narrow, then scroll around the active one with `‹`/`›` at the edges.
- **Toolbar**: back, forward (dimmed when there is no history that way) and reload, which becomes stop while a page loads; the **omnibox**, a rounded well showing a security indicator (green for `https`, amber with "Not secure" for `http`, a file glyph for local pages), the host emphasized and the path dimmed; the render mode (segments for visual, reader and page on wide terminals, the current mode's name or glyph on narrower ones; click to change); the engine badge (`native` or `chromium`, on wide terminals); and `⋮`, the menu (new tab, find, reload, render modes, close tab, page console, keyboard shortcuts, about, quit).
- **Omnibox**: click it, or press `o`, `Ctrl-L` or `F6`, to edit the address (it opens with the URL selected, so typing replaces it); `Ctrl-T` or `t` edits the address of a new tab. Suggestions come from what was typed, open tabs and pages visited this session: arrows or the mouse pick one, Enter goes, Esc cancels. Text with a scheme, a host (`example.com/docs`, `localhost:8080`) or a path goes there (`https://` is added to hosts); anything else is searched with `[ui] search_url`.
- **Loading**: a thin line under the toolbar sweeps while a page loads (it is driven by runtime ticks that stop when nothing loads) and the tab shows a spinner.
- **Status bubble**: the URL of the link under the pointer or focused, "Loading host…", or the prompt of link hints and typing into a page, at the bottom left of the page. Notices and errors appear as toasts at the bottom right and go away by themselves (click one to dismiss it).
- **Find bar**: `/` or `Ctrl-F` opens it at the top right of the page. It searches as you type and shows `3/17`; Enter or `↓` goes to the next match, `Shift-Enter` or `↑` to the previous, and its buttons do the same. Esc closes it; the matches stay highlighted for `n`/`N` until a second Esc.
- **Page console**: `F12` opens what the page's scripts logged and the errors nobody caught, over the lower third of the page; `e` shows only errors, `c` clears, `y` copies (OSC 52), Esc closes. Scrolling keys and the wheel move in it. The daemon keeps the last 500 entries (256 KB) of each tab in memory, across navigations and sleep, and drops them with the tab. `trowser console [--tab ID] [--level warn] [--clear] [--json]` prints them.
- **Keyboard shortcuts**: `?` or `F1` shows every key, grouped, with the keys from your config.

The chrome takes three rows (tab strip, toolbar, the thin progress line) on terminals at least 8 rows tall, fewer on shorter ones. Everything else floats over the page, so the page never moves for it, and scrolling only redraws the page (with terminal scroll regions where they help). The layout collapses at narrow widths (icon-only mode control, no engine badge, narrower tabs, the omnibox shows only the host) and stays usable at 60x20.

Page text in the chrome (titles, URLs) is reduced to one line without control characters.

```toml
[ui]
theme = "auto"     # auto (light when the terminal says its background is light), dark or light
icons = "unicode"  # unicode, nerd (Nerd Font glyphs) or ascii
search_url = "https://lite.duckduckgo.com/lite/?q={}"
```

Colors are truecolor and reduced by BMUX for 256-color terminals; 16-color terminals get an ANSI palette.

Default keys (override them in the `[keys]` table of the config file; `?` lists them):

| Key | Action |
| --- | --- |
| `j`/`k`, `↓`/`↑`, `PgDn`/`PgUp`, `Space`, `g`/`G` | scroll |
| `Tab`/`Shift-Tab` | focus the next/previous link or control (its URL shows in the status bubble) |
| `Enter` | activate the focused link or control |
| `f` | label the visible links and controls; type a label to activate it |
| `/` or `Ctrl-F`, `n`/`N` | find in the page; matches are marked on the scrollbar |
| `o`, `Ctrl-L`, `F6` | edit the address |
| `t`, `Ctrl-T` | new tab |
| `b`/`←`/`Alt-←`, `Shift-F`/`→`/`Alt-→` | back, forward |
| `r`, `Ctrl-R`, `F5` | reload (stop while loading) |
| `K`/`J`, `]`/`[`, `Ctrl-Tab`/`Ctrl-Shift-Tab`, `Ctrl-PgDn`/`Ctrl-PgUp` | next/previous tab |
| `Alt-1`…`Alt-8` (or `Ctrl-1`…), `Alt-9` | switch to a tab, to the last tab |
| `x`, `Ctrl-W`, `X` | close the tab, close all tabs |
| `m` | switch render mode (visual, reader, page) |
| `F10` | menu |
| `?`, `F1` | keyboard shortcuts |
| `q` | quit |

Some terminals do not send `Ctrl-Tab`, `Ctrl-1`… or `Ctrl-PgDn`; the other keys of the same row work everywhere.

`doctor` reports BMUX terminal image capabilities and looks for a Chromium-compatible binary. CDP extraction currently launches a short-lived Chromium instance per navigation and uses DOM-based semantic extraction; accessibility-tree extraction and persistent browser process reuse are next.

## Development

```bash
clippier fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

Release builds come in three flavours, chosen at build time with `trowser_flavour` (or the
`trowser`, `trowser-speed`, `trowser-lean` and `trowser-plain` Nix packages):

```bash
nix develop -c cargo run -p trowser_flavour -- --flavour speed --install target/release/trowser
```

- `speed` (the default): profile-guided optimization, trained by running the binary being
  built over trowser's own pages (`tests/fixtures/pages`, `tests/corpus`, `tests/drive/pages`,
  and the framework pages in `tests/training`).
- `lean`: hot-code ordering, for a smaller resident executable (Linux, needs valgrind).
- `plain`: an ordinary release build, and the fallback when the others cannot be made.

`trowser --version` (`trowser 0.0.1 (speed, bmux_js)`) and `trowser doctor` name the flavour
a build became and its script engine. See `packages/flavour/README.md`.

Rendering is checked in these ways:

- `packages/terminal/tests/fixtures.rs` renders the page models in `tests/fixtures/pages/*.json` (captured from the HTML fixtures beside them) and compares them with the `*.reader.txt`/`*.page.txt` snapshots. `TROWSER_UPDATE_SNAPSHOTS=1 cargo test -p trowser_terminal --test fixtures` accepts new output.
- `packages/cli/tests/native_fixtures.rs` loads the HTML fixtures into the native backend and checks the same snapshots; where the engines legitimately differ (cell-rounded spacing, no shadow DOM) it checks `*.native.reader.txt`/`*.native.page.txt` instead. `packages/browser-native/tests/extraction.rs` compares block outlines with the CDP captures the same way (`*.native.outline.txt`).
- `packages/cli/tests/daemon/chromium.rs` checks tabs on an installed Chromium, on a temporary profile: `TROWSER_CHROMIUM=1 cargo test -p trowser_cli --test daemon chromium`. Without the variable these tests are skipped.
- `tests/drive/*.drive` drive the real interactive browser with [`bmux drive`](https://github.com/BSteffaniak/bmux/blob/master/docs/agent-driving.md) and fail on wrong screens or a terminal left in a bad state. After `cargo build --release`, from the repository root: `bmux drive run tests/drive/article.drive --size 100x30,60x20` (each run starts trowser through `tests/drive/fresh-profile.sh`, which gives it a new profile and runtime directory under `/tmp` and stops its daemon afterwards, so no run restores tabs another left behind). Local files open on the native engine under the default `auto` backend, so these scripts exercise it; `native.drive`, `visual.drive`, `timers.drive` and `scroll.drive` cover visual mode (typing, find, link hints, a POST form, timers running while idle, a page that scrolls inside its own containers), and `chrome.drive` (at 100x30) drives the tab strip, the omnibox, the toolbar buttons and the find bar by mouse and keyboard; `print.drive` opens the print preview (`p`: the page on paper, with `@media print` styles, page breaks and `@page` margin boxes). `stream.drive` shows a response while it comes and needs its local server built as well: `cargo build --release -p trowser_browser_native --example stream_server`.

The native engine is also measured against Chromium with the differential harness in `packages/differential`. It loads each page through both backends and compares the DOM after scripts, computed styles, border-box geometry at 1024x768 (±1 px) and the extracted semantic blocks, matching elements by tag, `nth-of-type` and id path:

- `trowser diff <url-or-file>... [--json]` prints per-category match rates, the first mismatches with element paths, and a summary score. It is a development tool, so it is only built with the CLI's `differential` feature: `cargo run -p trowser_cli --features differential -- diff tests/corpus/flex.html`. Options: `--viewport 1024x768`, `--geometry-tolerance 1`, `--max-mismatches 20`, `--settle-ms 100`, `--chromium <path>`, `--no-native-scripts`.
- It needs a Chromium-compatible browser. `trowser doctor` shows the one trowser finds (the config's `browser.binary`, then Chrome, Chromium, Brave or Edge on `PATH`). Without one, `nix shell nixpkgs#chromium` provides one (about 350 MiB to download from the binary cache); prefix the commands with `nix shell nixpkgs#chromium -c`.
- The corpus is `tests/fixtures/pages/*.html` plus the small self-written layout and script pages in `tests/corpus/` (floats, flex, grid, tables, positioned, box model, inline text, script-built DOM, events and timers). `TROWSER_DIFFERENTIAL=1 cargo test -p trowser_differential --test corpus` fails if any page scores below `tests/corpus/baseline.json`; add `TROWSER_UPDATE_BASELINE=1` to record new scores after an intended change. Without `TROWSER_DIFFERENTIAL=1`, or without Chromium, the test skips.

See `AGENTS.md` for architecture and validation rules.
