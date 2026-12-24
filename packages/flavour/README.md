# trowser_flavour

Builds the `trowser` binary as a release flavour with
[`bmux_build_flavour`](https://github.com/BSteffaniak/bmux/tree/master/packages/build-flavour):

| Flavour | What it does |
| --- | --- |
| `speed` (default) | Profile-guided optimization, trained on trowser's own pages |
| `lean` | Hot-code ordering for a smaller resident executable (Linux, needs valgrind) |
| `plain` | An ordinary release build, and the fallback |

```sh
nix develop -c cargo run -p trowser_flavour -- --flavour speed --install target/release/trowser
```

The training runs the binary being built, headless, through its own daemon: every page of
`tests/fixtures/pages`, `tests/corpus`, `tests/drive/pages` and `tests/training` is printed
(`trowser --backend native print`) and opened (`open --non-interactive`), each with a fresh
profile and daemon that is stopped cleanly, so it writes its profile. The `tests/training`
pages run React, Vue, Chart.js, D3 and Mermaid from bmux_html's vendored bundles (found with
`cargo metadata`, copied beside the pages under `target/flavour/training`), on the build's own
script engine: `bmux_js`, unless the extra cargo arguments choose another.

Anything missing or failed (llvm-profdata of rustc's LLVM, valgrind, failed training, a
profile the build did not apply) falls back to `plain` with a warning; `--strict` fails
instead. `trowser --version` and `trowser doctor` name the flavour the build became
and its script engine.
