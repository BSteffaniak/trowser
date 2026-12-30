# trowser_browser_native

Native browser backend for trowser: one `bmux_html` document per tab, hosted
inside the daemon, with the semantic page built straight from the engine's DOM.

- `fetch`: documents over `http(s)://` (through `net`), `file://` URLs and
  local paths, under redirect, timeout and size limits. Directories render as
  an index page; text files as preformatted text. Form submissions (GET and
  POST) navigate through the same path.
- `net`: the network stack. `bmux_web_fetch` (WHATWG Fetch: CORS, CSP,
  cookies, redirects, MIME sniffing) over a `switchy_http` transport
  (`HttpTransport`, one network thread shared by every tab) for navigations
  and for every page subresource, script `fetch()` / XHR and `sendBeacon`;
  scripts read the bodies of `fetch()` and XHR while they come, at most two
  pieces of 64 KiB ahead of them, and only the head has to come in time;
  `NativeFetchHost` for `file:` (under the local-file policy) and `blob:`
  URLs; `ProfileCookies`, the profile's cookie jar, which the daemon owns and
  persists as JSON in the profile's state directory
  (`<state>/profiles/<profile>/cookies.json`; temporary and private profiles
  keep cookies in memory). Document response headers reach the engine, so
  `Content-Security-Policy` and `Referrer-Policy` apply. The subresource
  policy (images, fonts, local, network) maps onto fetch's `ResourcePolicy`.
- `host`: the `TabHost` interface. `ThreadTabHost` runs each tab's document on
  its own worker thread in the daemon; `IsolationMode::Process` is reserved for
  a later process-per-site host.
- `extract`: the DOM walk that produces `trowser_render::SemanticPage`, the
  counterpart of `trowser_browser_cdp`'s `extract.js` (same block shapes,
  regions and inline runs). All text is sanitized.

Features: `native-engine` (default; the owned `bmux_html` engine,
`HtmlEngine::native()`, required to load pages), `native-scripts` (page scripts
on the owned `bmux_js` engine), `native-scripts-quickjs` (page scripts on
QuickJS instead, the fallback and comparison engine until it is removed; build
it without `native-scripts`, since with both bmux_js runs them),
`native-images` (inline SVG and SVG images as raster islands), `native-http3`
(HTTP/3 with servers that announce it, where `FetchLimits::http3` allows it).

Page scripts are bounded by `ScriptLimits` in `NativeBackendConfig` (the
daemon fills it from `[resources]`): a heap bound per document (a page over it
stops scripting and keeps its last render; on QuickJS a heap filled by small
allocations may end only the script that filled it), a CPU budget per script turn (an
unresponsive script is interrupted; later turns still run), and the bound of
the compiled-script cache every tab of the process shares. bmux_js also shares
its prelude's definitions image across the daemon's tabs. A tab sent to the
background (`set_hidden`) offers the code it compiled to that cache, so other
tabs loading the same scripts start from it compiled; a document also offers
after it has been ticked a while and when it closes (a tab put to sleep closes
its document).

Known differences from the CDP backend: no shadow DOM (custom elements that
attach shadow roots render their light DOM only), no image previews, media playback is not supported yet, and charset
detection covers UTF-8 and Latin-1 only.
