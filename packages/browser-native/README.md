# trowser_browser_native

Native browser backend for trowser: one `bmux_html` document per tab, hosted
inside the daemon, with the semantic page built straight from the engine's DOM.

- `fetch`: documents over `http(s)://` (`switchy_http` on `switchy_tcp` and
  rustls), `file://` URLs and local paths, under redirect, timeout and size
  limits. Directories render as an index page; text files as preformatted text.
- `host`: the `TabHost` interface. `ThreadTabHost` runs each tab's document on
  its own worker thread in the daemon; `IsolationMode::Process` is reserved for
  a later process-per-site host.
- `extract`: the DOM walk that produces `trowser_render::SemanticPage`, the
  counterpart of `trowser_browser_cdp`'s `extract.js` (same block shapes,
  regions and inline runs). All text is sanitized.

Features: `native-engine` (default; the owned `bmux_html` engine,
`HtmlEngine::native()`, required to load pages), `native-scripts` (page scripts
on QuickJS), `native-images` (inline SVG and SVG images as raster islands).

Known differences from the CDP backend: no shadow DOM (custom elements that
attach shadow roots render their light DOM only), no image previews, form
submission and media playback are not supported yet, and charset detection
covers UTF-8 and Latin-1 only.
