# Owned web engine plan

Status: draft, 2026-12-20.

trowser moves from "Chromium renders, we extract" to "our own Rust engine renders, Chromium is a
fallback". The generic engine lives in **bmux** (grown out of `bmux_html`), networking in
**MoosicBox `switchy_*`**, and trowser is the first full consumer: a real browser app on top of
them. bcode pages are the second consumer and the first compatibility target.

The follow-up work (making `bmux_js` the fastest and leanest interpreter, scrolling at any page
size, the web bridge, startup snapshots and the remaining gaps) is planned in
[engine-performance-plan.md](engine-performance-plan.md).

## Decisions

| Topic | Decision |
| --- | --- |
| Relationship to Chromium | Native engine is the default backend; `browser-cdp` stays as an opt-in / automatic fallback. |
| What we own | HTML parser + DOM, CSS + layout + text, JavaScript engine, SVG / canvas / images, networking. Reuse and harden existing bmux / bcode / switchy crates before writing new ones. |
| Where code lives | Generic engine crates in bmux (eventually trowser itself becomes a bmux-packaged product). Networking in `switchy_http` and friends. trowser holds only browser-app code: daemon hosting, tabs, sessions, policy, UI. |
| Compatibility target | bcode pages **and** React / SPA compatibility from the start. |
| Mermaid | Owned, pure-Rust `bmux_mermaid` written from the Mermaid syntax docs: no bundled JS, no WASM guest, no third-party renderer. Replaces `bmux_mermaid_render` and bcode's bundled `mermaid-*.min.js`. |
| Default render mode | Reader mode stays the default on every backend; visual page mode is a keypress (`m`) away. |
| URL parsing | New `switchy_url` crate (WHATWG). `switchy_http_wire`'s RFC 3986 `Url` stays for server use. |
| Threading / isolation | One document worker per tab on `switchy_thread` (and `switchy_async` / `switchy_time`) so it is simulatable. Isolation mode is always configurable; a process-per-site mode may come later. |
| JS sequencing | Run on QuickJS behind the existing `ScriptEngine` seam now; build the owned VM in parallel behind the same seam; switch when it passes the gates below. |
| Layout unit | Lay out in CSS px with a configurable cell size (default 8x16 px), then snap to the cell grid for painting. JS sees normal pixel geometry. |
| TLS | Keep `rustls` (via `switchy_rustls`). Everything above TLS is owned. |

## What exists today

### `bmux_html` (bmux, ~12.8k lines)

The right shape already: replaceable seams (`Dom` + `StyleEngine`, `LayoutEngine`, `Rasterizer`,
`ScriptEngine`, `Page`), a backend-neutral `LayoutSnapshot` (boxes, rules, text runs, raster
islands, links, focusables, anchors, bands), a worker thread per `Document` (to move onto `switchy_thread`), streaming documents,
`ResourceLimits`, `PagePolicy`, host bridges, and a deterministic `simulator` backend. Painted by
`bmux_html_view`. Used by `bcode_page_engine` and `bcode_tui_web`.

Third-party pieces it depends on, and what replaces each:

| Today | Role | Replacement |
| --- | --- | --- |
| `blitz-html` / html5ever | HTML parsing | `bmux_html_parser` |
| `blitz-dom` | DOM tree | `bmux_dom` |
| `stylo` | CSS cascade, computed style | `bmux_css` |
| `taffy` (via Blitz) | block / flex / grid / table layout | `bmux_layout` |
| `parley`, `icu_provider` | text layout, segmentation | `bmux_text` (on `bmux_unicode_segmentation`) |
| `rquickjs` (QuickJS, C) | scripts | `bmux_js` (interim: keep QuickJS) |
| `resvg` | SVG + image islands | `bmux_svg` |
| `vello_cpu` | Canvas 2D | `bmux_canvas` |
| `skrifa`, `ab_glyph`, `fontdb` | fonts | `bmux_fonts` (own OpenType parsing / raster) |
| `png` | PNG encode | `bmux_raster` own encoder (decode is already owned) |

### Already owned and reusable

- **bmux**: `bmux_raster` (PNG / JPEG / BMP decode, transforms), `bmux_gif`, `bmux_deflate`
  (zlib / gzip, bounded), `bmux_unicode_segmentation` (graphemes), `bmux_cell_geometry` (cell
  widths), `bmux_codec`, `bmux_tui*`, `bmux_html_view`, `bmux_markdown`, `bmux_mermaid_render`
  (an embedded WASM guest; replaced by the owned `bmux_mermaid`, see Track G).
- **MoosicBox / switchy**: `switchy_http_wire` (sans-IO HTTP/1.1 + WebSocket, RFC 3986 URL,
  redirects, smuggling-safe framing), `switchy_http` native client over `switchy_tcp` +
  `switchy_rustls`, simulator support throughout (`switchy_async`, `switchy_fs`, `switchy_time`,
  `switchy_random`), `switchy_digest`.
- **HyperChad** has its own layout calculator and `tl`-based HTML parsing, but its model is not
  CSS. We do not build on it; HyperChad's bmux renderer may later consume the new engine instead.

### trowser (~11.8k lines)

Chromium over CDP in the daemon → DOM-based extraction → `trowser_render::SemanticPage` keyed
blocks → bmux `VirtualListComponent` in the client. (Since then `browser-native` hosts the
owned engine as the default backend; see Track F's status.) The `BrowserBackend` trait
(`packages/browser/src/lib.rs`) is small: `capabilities`, `navigate`, `extract_page`.

## Target architecture

```
                      trowser (app)                              bcode (app)
  ┌──────────────────────────────────────────────┐        ┌──────────────────────┐
  │ cli · client · terminal (bmux_tui)           │        │ page engine · tui-web│
  │ server/daemon: tabs, sessions, policy        │        └──────────┬───────────┘
  │   ├─ browser-native  (default)  ─────────────┼──────┐            │
  │   └─ browser-cdp     (fallback)              │      │            │
  └──────────────────────────────────────────────┘      ▼            ▼
                                              ┌──────────────────────────────┐
  bmux                                        │ bmux_html  (facade + seams)  │
                                              │ Document worker, policy,     │
                                              │ LayoutSnapshot, streaming    │
                                              └──┬────────┬────────┬──────┬──┘
                ┌────────────────────────────────┘        │        │      │
                ▼                                         ▼        ▼      ▼
  bmux_html_parser → bmux_dom → bmux_css → bmux_layout → bmux_paint   bmux_web_api
                                     ▲          ▲            │         (DOM/Web IDL
                                bmux_text ──────┘            │          bindings over
                                bmux_fonts                   ▼          JsRuntime)
                                bmux_svg · bmux_canvas · bmux_raster        │
                                                                     ┌──────┴──────┐
                                                                     ▼             ▼
                                                                  bmux_js     QuickJS
                                                                  (owned)     (interim)
  MoosicBox / switchy
  switchy_url (WHATWG) · switchy_http_wire (+HTTP/2, HPACK) · switchy_http (pool, cookies,
  cache, decoding) · bmux_web_fetch (fetch semantics, CORS, CSP, MIME sniffing, policy)
```

### bmux engine crates

Every crate follows bmux conventions: `*_models` split where wire types are shared,
`fail-on-warnings`, `BTreeMap`, minimal default features, `profiling` on hot paths, no terminal
code below `bmux_paint`.

| Crate | Owns |
| --- | --- |
| `bmux_html_parser` | WHATWG tokenizer + tree builder (all insertion modes, adoption agency, foster parenting, foreign content, templates), encoding sniffing, streaming input, `innerHTML` / fragment parsing. Builds through a `TreeSink` trait so it targets `bmux_dom` and the simulator alike. |
| `bmux_dom` | Arena DOM with generational `NodeId`s: nodes, attributes, shadow roots and slots, ranges and selection, mutation records, event dispatch (capture / target / bubble, composed path), focus, form-associated state. Dirty bits feed restyle and relayout. |
| `bmux_css` | CSS Syntax 3 tokenizer / parser, Selectors 4 (`:is`, `:where`, `:has`, `:not`, nth-*), cascade with origins, `@layer`, `!important`, specificity, custom properties and `var()`, `calc()` / `min` / `max` / `clamp`, `@media`, `@supports`, `@container`, `@font-face`, `@keyframes`, CSSOM, computed + used values, incremental restyle using invalidation sets and a selector bloom filter. |
| `bmux_text` | Bidi (UAX 9), line breaking (UAX 14), word segmentation including dictionary scripts, shaping (owned OpenType GSUB / GPOS subset first), font fallback, `white-space`, `text-overflow`, hyphenation later. Cell mode measures in whole cells via `bmux_cell_geometry`. |
| `bmux_layout` | Box tree → fragment tree in CSS px: block and inline formatting contexts, floats, margin collapsing, positioned (absolute / fixed / sticky), flex, grid, tables, multicol later, overflow and scroll containers, intrinsic sizing, incremental relayout with a per-box cache. Exposes `getBoundingClientRect`, client / offset / scroll metrics, hit testing. |
| `bmux_paint` | Display list (stacking contexts, z-order, clips, opacity, transforms as bounded raster islands) → two outputs: a **cell projection** (snap fragments to cells, pick glyph or box-drawing per cell, colours, link regions) producing today's `LayoutSnapshot`, and a **pixel raster** for islands / screenshots. |
| `bmux_web_api` | Web platform bindings written once against a `JsRuntime` trait (objects, functions, promises, microtasks, GC handles), so they run on QuickJS now and `bmux_js` later. Covers DOM, events, timers, `requestAnimationFrame`, fetch / XHR, history / location, storage, observers, URL, encoding, `structuredClone`, `queueMicrotask`, `customElements`, CSSOM, `matchMedia`, `console`. |
| `bmux_js` | Owned ECMAScript engine: lexer, parser (AST), bytecode compiler, register VM, precise tracing GC (incremental first, generational later), shapes / inline caches, builtins, owned regex engine, `Intl` subset, modules, async / generators, Proxy / Reflect, WeakRef / FinalizationRegistry. Interpreter only at first; a baseline JIT is explicitly out of scope until the interpreter is correct. |
| `bmux_svg` | SVG DOM-to-display-list (paths, shapes, gradients, patterns, text, `use`, masks / clips, filters subset), drawn by `bmux_raster`. |
| `bmux_canvas` | Canvas 2D on an owned anti-aliased rasterizer (paths, fills, strokes, gradients, images, text, compositing). |
| `bmux_raster` (extend) | Owned PNG encoder, WebP decode, AVIF later, colour management basics. |
| `bmux_fonts` (extend) | Owned OpenType / TrueType / WOFF2 parsing and glyph rasterization; system font discovery replacing `fontdb`. |

`bmux_html` stays the facade: the seams already in `seams.rs` gain a `native` backend made from
the crates above. `blitz` and `resvg` stay as alternative backends until the native backend reaches
parity on the conformance suites, then they are removed. `simulator` stays for consumer tests.

### switchy networking

| Crate | Work |
| --- | --- |
| `switchy_url` (new) | WHATWG URL Standard parsing and serialization (IDNA / punycode, percent-encoding sets, `URLSearchParams`), separate from the RFC 3986 parser the server side uses. |
| `switchy_http_wire` | HTTP/2 framing, HPACK, flow control, stream state (sans-IO, like the HTTP/1.1 code). HTTP/3 is a later question. |
| `switchy_http` | Connection pool (per-origin, h2 multiplexing, keep-alive), cookie jar (RFC 6265bis, SameSite, partitioning later), HTTP cache (RFC 9111), content decoding (gzip / deflate via `bmux_deflate`, then owned brotli and zstd), proxy support, timeouts and limits. |
| `bmux_web_fetch` (bmux, new) | The Fetch Standard on top: request modes, CORS preflight, CSP, referrer policy, mixed-content blocking, MIME sniffing, `data:` / `blob:` URLs, resource-blocking policy hooks. The `NetworkPolicy` in `bmux_html_models` becomes the policy input. |

### trowser integration

- **`packages/browser-native`** (new): implements `BrowserBackend` by hosting `bmux_html`
  documents inside the daemon. One document worker per tab on `switchy_thread` (isolation mode configurable); the daemon keeps owning lifecycle,
  cookies, storage, policy, and memory limits.
- **Two outputs per tab**:
  - *Reader*: `SemanticPage` built straight from our DOM and an owned accessibility tree. This is
    faster and more accurate than CDP extraction, with no JS round trip.
  - *Page*: the cell-snapped visual layout (`LayoutSnapshot`) painted with `bmux_html_view`.
    This is text-native output, not a screenshot.
- **IPC**: new versioned `trowser_ipc` messages for layout snapshots and incremental deltas
  (band-level diffs keyed by `Band` / box ids), input events (`InputEvent` already exists in
  `bmux_html_models`), focus, find, and scroll. These need round-trip tests.
- **Fallback routing**: per-site policy plus automatic fallback to `browser-cdp` when the native
  engine reports an unsupported feature, crashes, or exceeds limits. The user can force a backend
  per tab.
- **Memory**: suspending a tab drops layout and paint, and later the JS heap (serialize the URL,
  history state, and form state, then reload). Native tabs cost far less than a Chromium
  renderer, and that is a headline goal.

## Phasing

Work runs in parallel tracks. Each phase has an exit gate. Nothing waits on the JS engine.

### Track 0: harness first (start immediately)

- Vendored or fetched conformance suites with pass-rate reporting and regression gates:
  html5lib-tests, a curated WPT subset (dom, html/syntax, css/selectors, css/css-flexbox,
  css/css-grid, css/CSS2, fetch, url, encoding, events), and test262.
- Fixture corpus: every bcode page kind, the Mermaid syntax examples, React / Vue / Svelte / Preact
  TodoMVC, a React Router SPA, a Next.js static export, plus saved snapshots of documentation,
  article, wiki, and forum sites.
- **Differential testing against Chromium**: load the same fixture through `browser-cdp` and the
  native backend, then compare DOM serialization, computed styles, and box geometry. The existing
  CDP backend becomes our oracle.
- Fuzzing (`cargo fuzz`) for the HTML, CSS, JS, URL, and HTTP parsers. Benchmarks for parse,
  style, layout, paint, and JS turn time.
- trowser end-to-end tests: extend `tests/drive/*.drive` and fixture snapshots to the native
  backend.

### Track A: engine core (bmux)

1. **Pixel layout unit in `bmux_html` now, still on Blitz.** Switch from the synthetic cell font
   to CSS px plus cell snapping. This de-risks `bmux_paint`'s projection early and fixes JS
   geometry for SPAs today.
   *Gate:* bcode page snapshots unchanged or improved.
2. **`bmux_html_parser` + `bmux_dom`** replace `blitz-html` / `blitz-dom` behind the seams.
   *Gate:* 100% of html5lib tokenizer and tree-construction tests; WPT `dom/` pass rate tracked;
   React reconciliation fixtures pass on QuickJS.
3. **`bmux_css`** replaces Stylo.
   *Gate:* WPT selectors and cascade subsets; computed-style differential within tolerance on the
   corpus.
4. **`bmux_text` + `bmux_layout` + `bmux_paint`** replace Taffy and Parley. Blitz removed.
   *Gate:* WPT CSS2 / flexbox / grid subsets; box-geometry differential against Chromium on the
   corpus; no bcode page regressions; layout perf at or better than the Blitz backend.

### Track B: web APIs for SPAs (bmux, on QuickJS)

Runs alongside Track A because bindings target the seams, so they work on the Blitz backend first
and the native one later.

1. Extract the existing QuickJS bindings (`bmux_html/src/quickjs`) into `bmux_web_api` over a
   `JsRuntime` trait.
2. SPA essentials: ES modules and dynamic `import()`, correct script ordering
   (`async` / `defer` / `module`), microtask checkpoints, the full event model, History API +
   `popstate` / `hashchange` (client-side routers), fetch / XHR / `AbortController`, `URL`,
   `TextEncoder`, `structuredClone`, `MutationObserver`, `ResizeObserver`,
   `IntersectionObserver`, `matchMedia`, storage, `customElements` + shadow DOM, CSSOM writes,
   `getComputedStyle`, focus / selection APIs, form APIs, `requestIdleCallback`.
3. **Gate:** React 18 / 19 (client and hydration), Vue 3, Svelte, and Preact TodoMVC pass
   scripted interaction tests; a React Router app navigates; WPT `dom/events`, `html/webappapis` subsets tracked.
4. Later: IndexedDB, Web Workers (an additional JS heap per worker, which has a memory cost),
   `postMessage` / iframes with origin isolation, WebSocket (wire already exists), Web Crypto
   (on vetted primitives).

### Track C: owned JavaScript engine (bmux)

Long-running, starts immediately, and does not block anything.

1. Lexer, parser, and AST, checked against test262 `language/` parse tests; fuzzed.
2. Bytecode compiler + interpreter + GC; core builtins (Object, Function, Array, String, Number,
   Boolean, Symbol, Error, Math, JSON).
3. Promises / async / generators / iterators, Map / Set / WeakMap, typed arrays / ArrayBuffer,
   Proxy / Reflect, RegExp (owned engine), Date, modules.
4. Implement `JsRuntime` so `bmux_web_api` runs unchanged on it.
5. **Switch gate** (QuickJS → `bmux_js` by default): test262 pass rate at or above QuickJS on the
   tracked subset; the whole Track B gate suite green; turn time on the fixture corpus within 1.5x
   of QuickJS; heap usage at or below QuickJS; fuzzing clean for 30 days. After the switch, QuickJS
   stays behind a feature flag for one release, then is removed.
6. Later: shapes and inline-cache tuning, generational GC, a bytecode cache, a baseline JIT only if
   profiles demand it.

### Track D: networking (switchy + `bmux_web_fetch`)

1. WHATWG URL (WPT `url/` 100%).
2. Cookie jar, HTTP cache, content decoding, connection pool on the existing HTTP/1.1 client.
3. `bmux_web_fetch`: Fetch semantics, CORS, CSP, MIME sniffing, policy hooks; plug into
   `bmux_html`'s asset loader and `fetch()`.
4. HTTP/2 + HPACK in `switchy_http_wire`.
5. Owned brotli and zstd decoders.

*Gate:* WPT `fetch/` and `url/` subsets; the trowser corpus loads live with no reqwest anywhere in
the native path.

### Track E: graphics (bmux)

`bmux_svg` (replaces resvg) → `bmux_canvas` (replaces vello_cpu) → `bmux_fonts` OpenType
(replaces skrifa / ab_glyph / fontdb) → `bmux_raster` PNG encoder and WebP.
*Gate:* pixel-diff tests against the current backends on the bcode diagram and canvas fixtures.

### Track F: trowser as the consumer

1. Now: add `browser-native` on today's `bmux_html` (Blitz + QuickJS) so trowser exercises the
   whole path immediately. Use it for local files and simple sites; keep CDP as the default until
   the gate below.
2. IPC snapshot / delta messages, page mode with the visual layout, reader mode from the owned
   accessibility tree, input dispatch, find, focus.
3. Networking through `bmux_web_fetch` with the daemon owning the cookie / cache / storage
   profile.
4. Fallback routing policy and per-tab backend override.
5. **Native-default gate:** the corpus renders acceptably, the SPA suite passes, memory per tab is
   at most 20% of a Chromium tab, and there are no terminal-safety regressions (all page text
   still goes through sanitization).

Status (2026-12-20):

- Step 1 is done and `browser-native` now runs on the owned engine (`HtmlEngine::native()`,
  features `native-engine` / `native-scripts` / `native-images`); Blitz is no longer used by
  trowser.
- Step 2: visual page mode ships. IPC protocol 7 carries the cell `LayoutSnapshot` as
  `VisualFrame`s with band-level deltas keyed by band index and paint signature
  (`Request::VisualSnapshot` / `VisualInput`), input goes to `Document::dispatch` in the daemon
  (links, script navigation and forms navigate the tab: GET, and POST url-encoded, multipart or
  text/plain through the native fetcher with redirects and a history entry; fragments scroll),
  and the client paints with `bmux_html_view` as the `visual` render mode, scrolling with
  terminal scroll regions. Frames carry the engine's find matches for the client's query
  (highlighted, selected with `n`/`N`, marked on the scrollbar) and the pixels of the islands in
  view, sent once per content hash and painted with Kitty / Sixel / iTerm2 (alt text without
  graphics). The daemon ticks the focused visual tab's timers and animation frames on
  `next_wake` (leased by the client's requests, at most every 33 ms, paused for background tabs)
  and frames tell the client when to poll. `f` labels the snapshot's links and focus targets.
  Reader mode stays the default and is re-extracted from the live document after visual edits.
  Sessions record each tab's backend, so restored tabs keep their engine. Still open: mouse text
  selection with copy in visual mode, and local `file:` pages' relative images (bmux_html's
  asset loader only admits URLs under the document URL string).
- Step 4 has a first cut ahead of the gate: `auto` is the default backend and picks native for
  local files and `http(s)` (per-site overrides in `[browser.sites]`), falling back to CDP when
  native loading errors, times out, or extracts no content. The explicit `--backend` choices
  never fall back.
- Differential corpus (14 pages, nixpkgs Chromium 149, scrollbars hidden in the oracle): Blitz
  scored dom 0.998 / style 0.890 / geometry 0.004 / semantic 0.994 (mean 0.720); the native
  engine scores dom 1.000 / style 0.547 / geometry 0.217 / semantic 0.994 (mean 0.730). Style
  is low mostly because the native `computed_property` does not serialize flex, grid, inset,
  `clip`, `font-family`, `white-space` and `list-style-type` values; geometry because
  `line-height: normal` lays lines out at the font size.

### Track G: owned Mermaid (`bmux_mermaid`)

A pure-Rust Mermaid implementation written from the published Mermaid syntax documentation. It
has no JavaScript, no WASM guest, and no external parsing, layout, or rendering crates.

- **Parse**: a hand-written lexer and parser per diagram type into a typed AST with source spans
  and good error messages. Shared pieces are front matter / `%%{init}%%` config, directives,
  comments, themes, `classDef` / `style` / `linkStyle`, click callbacks, and markdown strings in
  labels.
- **Layout**: owned algorithms. Layered (Sugiyama) graph layout for flowcharts, class, state, and
  ER diagrams: cycle removal, layer assignment, crossing minimization, coordinate assignment,
  orthogonal / spline edge routing, and subgraph clusters. Sequence and timeline layout is linear;
  Gantt is time-axis; pie / quadrant / XY are charts; mindmap and gitGraph use tree layout.
- **Library-first layering**: parsing is the core and has no display opinions. It produces the
  public typed AST per diagram plus a diagram-neutral `Graph` (nodes, edges, ports, nested
  groups, direction, semantic shapes, styles) for every graph-shaped diagram, so any consumer can
  render it however it likes. Everything below is an opt-in Cargo feature:
  - `layout`: the crate's own layout → `Scene`;
  - `svg` / `cells`: the built-in renderers;
  - `arrange`: lay out the `Graph` with `bmux_arrange`, the layered layout bdag, b9s and bcode
    atlas already use;
  - `plane`: a first-class adapter to `bmux_tui_components`' plane, an interactive pannable /
    foldable graph;
  - `compat`: the old `bmux_mermaid_render` API.
  The crate's own layered layout and `bmux_arrange` overlap. A follow-up merges them into one
  layered layout in `bmux_arrange` (network simplex, Brandes–Köpf, and per-subgraph direction,
  added to arrange's zones, folds and incremental stability).
- **Built-in output** from one diagram scene model (features `svg` / `cells`):
  - a cell-native rendering (box drawing plus text) for terminals;
  - an SVG / display list drawn by `bmux_svg` / `bmux_raster` for image-capable terminals and the
    web engine;
  - SVG text for export.
- **Rollout order**: flowchart → sequence → class → state → ER → Gantt → pie → mindmap → timeline
  → gitGraph → journey / quadrant / XY / the rest.
- **Testing**: every example in the Mermaid syntax docs as a parse fixture; layout snapshot tests
  (cell and SVG); fuzzing the parser; visual comparison against mermaid.js output as an *offline*
  reference only (never shipped).
- **Consumers**: `bmux_markdown` (replacing `bmux_mermaid_render`), bcode pages (dropping the
  bundled `mermaid-10.9.1.min.js` and its JS library path), and the web engine. Inside HTML,
  `<pre class="mermaid">` blocks are recognized and rendered natively, so pages that only load
  mermaid.js to draw diagrams render without running it.
- *Gate*: each diagram type is switched over in bcode and bmux once its doc examples parse and its
  snapshots are reviewed; `bmux_mermaid_render` and the bundled JS are deleted when every diagram
  type bcode uses is covered.

bcode switches `bcode_page_engine`'s `html-pages` feature to the native backend at the end of
Track A step 4 plus Track B's gate.

## Cross-cutting rules

- **Determinism**: everything runs under switchy's simulator (`switchy_thread`, `switchy_async`,
  `switchy_time`, `switchy_random`, network, fs), so engine and network bugs reproduce exactly
  from a seed. No direct `std::thread`, `std::sync` primitives, `std::time`, or `tokio` in engine
  crates; use the switchy equivalents.
- **Configurable isolation**: the daemon's tab hosting goes through one interface with a
  thread-per-tab implementation now. A future process-per-site implementation plugs in behind the
  same interface, selected in config per profile / site.
- **Bounds everywhere**: `ResourceLimits` covers heap, CPU per turn, DOM node count, style rule
  count, layout depth, decode sizes, and network bytes. Failing work degrades the document instead
  of crashing it (this mirrors today's panic-to-error-snapshot behaviour).
- **Incrementality**: dirty-bit propagation DOM → style → layout → paint → snapshot delta. Never
  relayout or repaint the world on a keystroke.
- **Terminal safety**: page text never reaches the terminal raw; sanitization stays in
  `trowser_render` / `bmux_html_view`.
- **Security**: memory-safe Rust everywhere except rustls' crypto; same-origin policy enforced in
  `bmux_web_fetch` and the bindings; one JS heap per origin-site; process-per-site isolation is an
  optional mode after native-default.
- **Profiling**: `profiling` spans on parse, restyle, layout, paint, JS turns, and IPC; zero cost
  unless enabled; `TROWSER_TRACE=1` surfaces them.

## Risks

- **Scope.** This is a browser engine. Mitigation: parallel tracks, hard gates, the Chromium
  fallback always available, and the differential oracle to spend effort where breakage actually
  is.
- **JS engine performance.** An interpreter may be too slow for big SPA bundles. Mitigation:
  keep QuickJS until the switch gate; profile-driven IC / GC work; bytecode caching.
- **Text shaping breadth.** Complex scripts and emoji need real OpenType work. Mitigation: cell
  mode needs less shaping fidelity than pixel output; fall back to `skrifa` behind a feature until
  `bmux_fonts` catches up.
- **Spec drift.** Mitigation: keep WPT / test262 snapshots fresh on a schedule; track pass rates
  in CI.

## Open questions

- None outstanding. Resolved: reader-mode default, `switchy_url`, owned `bmux_mermaid`,
  threads now with configurable isolation on `switchy_thread`.
