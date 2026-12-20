# trowser_differential

Differential testing of trowser's native engine (`trowser_browser_native`)
against Chromium (`trowser_browser_cdp`, the oracle). A development and test
tool: it is not part of the default `trowser` binary.

Both backends load the same page and report a backend-neutral
`trowser_browser::PageInspection`:

1. the DOM after load and scripts;
2. computed values of a fixed property list per element
   (`trowser_browser::DEFAULT_STYLE_PROPERTIES`: display, position, float,
   visibility, width, height, margins, padding, font-size, font-weight, color,
   background-color, flex and grid properties);
3. border boxes in CSS px at a fixed viewport (1024x768 by default; Chromium
   runs with scrollbars hidden, since trowser's engines draw none, and the
   native engine reports its unsnapped pixel layout, `node_rect_px`);
4. trowser's extracted `SemanticPage`.

Elements are matched by a stable path: tag plus `nth-of-type` index for every
ancestor, plus `#id` when present (`html[1]/body[1]/main[1]#content/p[2]`).

## Comparison

| Category   | One comparison per                         | Matches when                                                  |
| ---------- | ------------------------------------------ | ------------------------------------------------------------- |
| `dom`      | element path in either page                | both have it with equal attributes (sorted) and own text      |
| `style`    | (element, property) the oracle reports     | values are equivalent: colors by RGBA, px lengths within the tolerance, numbers, keywords |
| `geometry` | element either page gives a box            | x, y, width and height all within the tolerance (±1 px)       |
| `semantic` | block in either page                       | the block is on the longest common subsequence of `kind text` signatures |

Text policy: whitespace-only text nodes are dropped and other text is
whitespace-collapsed, except inside `pre`/`textarea`. Attributes trowser's
extractors add (`data-trowser-*`) are ignored. Where the oracle does not
render an element (`display: none`) only `display` is compared, and its
subtree (all of `<head>`, for example) is skipped for styles.

A page's score is the mean of its category match rates. Reports list the
first N mismatches per category with element paths (`--max-mismatches`), a
per-category summary and the mean score, as text or JSON. All page-controlled
text in reports is sanitized.

## Running

```bash
# Needs a Chromium-compatible browser; `trowser doctor` shows the one found.
nix shell nixpkgs#chromium -c cargo run -p trowser_cli --features differential -- \
  diff tests/corpus/flex.html https://example.com/ [--json]
```

The corpus gate (`tests/corpus.rs`) runs `tests/fixtures/pages/*.html` and
`tests/corpus/*.html` and fails when a page scores below
`tests/corpus/baseline.json` (with 0.005 slack):

```bash
TROWSER_DIFFERENTIAL=1 cargo test -p trowser_differential --test corpus
TROWSER_DIFFERENTIAL=1 TROWSER_UPDATE_BASELINE=1 cargo test -p trowser_differential --test corpus
```

Without `TROWSER_DIFFERENTIAL=1`, or when no Chromium is found, the gate
skips and passes. The baseline was recorded for the owned native engine
(`HtmlEngine::native()`) against nixpkgs Chromium 149 on Linux; geometry
and styles depend on installed fonts, so regenerate it on the machine that
runs the gate if scores drift for reasons other than engine changes. Run the
test binary outside a shell that sets `LD_LIBRARY_PATH` (such as the dev
shell), or nixpkgs Chromium may fail to start.

## Memory

A run starts one headless Chromium (temporary profile, no resource blocking)
and one native document per page, shut down when the run ends.
