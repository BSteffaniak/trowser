# Engine performance plan

The owned engine works end to end ([engine-plan.md](engine-plan.md)). This plan covers the
work that is left. It has two goals:

- **`bmux_js` becomes the fastest and most memory-efficient JavaScript interpreter there is:**
  lightweight, self-contained, no third-party engine code.
- **Every remaining gap is solved at the architecture level:** scrolling large pages, the
  bridge between scripts and the DOM, startup cost per document, test infrastructure and the
  smaller engine gaps.

Large rearchitectures are in scope. Public APIs may change where the change makes the system
faster or simpler: `bmux_js`'s embedding API, `bmux_web_api`'s engine traits, and
`bmux_paint`'s display list. Each change lands as a sequence of verified steps on master, never
as one long-lived branch.

## Status (2026-12-24)

- **G1 switch: done in trowser.** `bmux_js` is the default script engine. QuickJS stays an
  opt-in build feature (`native-scripts-quickjs`) for one release cycle and is then removed.
  bcode still uses QuickJS; its switch is a separate decision.
- **Track B: done in trowser.** `speed`, `lean` and `plain` builds, the Nix packages and a
  release workflow exist. The workflow has not run on GitHub yet.
- **Still open:** what is left of the engine tracks below, new J0 baselines and cycle numbers
  from a quiet machine, then Track T, QuickJS removal, and the full test262 corpus at the very
  end.

## Where we started (2026-12-21)

| measure | QuickJS | bmux_js | ratio |
| --- | ---: | ---: | ---: |
| test262 (27 436 vendored) | 27 250 | 27 279 | better |
| page turn, cold (react / router / chart.js) | 42 / 33 / 155 ms | 95 / 81 / 298 ms | 2.2x / 2.5x / 1.9x |
| page peak RSS growth (react) | 15.6 MB | 22.3 MB | 1.43x |
| workloads, time geomean | | | 1.84x |
| workloads, heap geomean | | | 1.55x |
| instructions, one cold react run | 350 M | 800 M | 2.3x |
| allocator calls, one cold react run | 81 K | 650 K | 8x |

Where the time and memory go:

1. **Allocation volume.** Strings and `BigInt`s are `Rc` allocations. Property vectors, element
   vectors, environment slot vectors, boxed closures and argument vectors are separate `malloc`
   calls. `malloc` / `free` alone is about a tenth of page time and a quarter of splay.
2. **Cells.** Every object is an 88-byte cell regardless of size, and its properties live in a
   separate `Vec`. Tracing is mark-sweep over the whole heap, and the heap may double between
   collections.
3. **Compiled code.** Instructions are a fixed 16 bytes, and every inline-cache site keeps a
   24-byte entry from the start. Compiled code is the largest heap consumer on the pages (about
   1.9 MB for react), and most of it runs once.
4. **Runtime support paths.** The generic `[[Get]]`, native calls, computed keys, for-in and
   property definition still use the 16-byte `Value` and build property descriptors. Together
   they account for more than the dispatch loop does.
5. **The bridge.** `bmux_web_api::JsRuntime` is engine-neutral, and that costs something on
   every DOM call:
   - string keys, interned on every `get` / `set`;
   - `Vec` argument lists;
   - boxed closures;
   - an optional `Rooted` handle per value.

   The DOM itself is a 234 KB JavaScript prelude over 17 native entry points. Every document
   compiles it (or loads it from the code cache) and runs it before the page's first script.
6. **Paint on scroll.** A scroll offset change flattens the whole fragment tree again
   (`FragmentTree::rescrolled`), rebuilds the whole display list (`bmux_paint::build`) and
   projects all of it onto cells (`cells::project`). Cost grows with the size of the page, not
   with what is visible: about 100 ms on a 20 000-element page.

## Targets

"Fastest and most memory-efficient" is measured against named engines, on the same machine,
with the same harness. The comparison set:

| engine | why it is in the set |
| --- | --- |
| QuickJS (rquickjs 0.15) and QuickJS-ng | the default until G1; the reference for small, embeddable engines |
| Hermes (interpreter) | built for low memory and fast startup on mobile |
| V8 `--jitless` (Ignition, through `node --jitless`) | the fastest mainstream interpreter: hand-tuned, generated machine-code handlers |
| JavaScriptCore with JIT disabled (LLInt) | the other assembly-level interpreter |
| Boa | the reference Rust engine |

Gates, in the order they unlock things:

| gate | time | memory | unlocks |
| --- | --- | --- | --- |
| **G1 switch** | page turns ≤ 1.0x QuickJS, cold and warm | per-document private memory ≤ 1.0x QuickJS, and resident code plus relocation-dirtied pages ≤ 1.0x QuickJS | `bmux_js` becomes the default; QuickJS deleted after one release cycle |
| **G2 lead** | beats QuickJS-ng, Hermes and Boa on every page gate and on workload geomean | lowest peak of the whole set on every page gate and workload | "fastest small engine" |
| **G3 best** | page turns (cold) below V8 `--jitless`; workload geomean within 1.2x of V8 `--jitless` and LLInt | still lowest of the set | "fastest interpreter" on real pages |

- **Memory is judged in two parts.**
  - Per-document private memory (anonymous and dirty pages that grow while a page runs) is what
    scales with tabs in the long-lived daemon.
  - The binary's resident code and the pages its relocations dirty at load are paid once per
    process, so they have their own leanness target.
  - Attribution (`bench_engines --peak-sites`) showed that on every small page the remaining
    gap to QuickJS was executable pages (+1.5–1.7 MB): about 8 MB resident against 6.5 MB, plus
    about 1.3 MB dirtied by pointer tables in statics. Data memory was already at or below
    QuickJS on most pages, and mermaid peaked 27 MB lower.
- **Pages are judged cold.** For a browser, cold page time is the metric that matters, and
  there snapshots, laziness and a small heap beat raw dispatch speed.
- **G3 is a stretch goal.** V8's and JavaScriptCore's interpreters are generated machine
  code. Matching them on tight numeric loops in Rust needs the dispatch work in phase J8.

Fixed per-document targets:

| measure | target |
| --- | --- |
| empty document (realm + DOM prelude) | under 300 KB private memory |
| empty document, time to first script | under 0.2 ms (QuickJS today: about 1.3 MB, about 1 ms) |
| compile throughput | at least 2x QuickJS (today 0.37x) |

## Decisions

- **Interpreter only, no JIT in the default build.** "Lightweight and self-contained" rules out
  shipping a JIT, and a terminal browser's workloads are dominated by startup and allocation,
  not hot loops. The bytecode, feedback and deoptimization design (quickening with guards)
  leaves room for an optional, feature-gated baseline JIT later. That is an open question, not
  part of this plan.
- **Registers are 8 bytes; heap slots are 4.** Registers and the value stack keep the 8-byte
  NaN-boxed `Val`, which gains an int32 tag. Object slots, elements and environments store a
  4-byte compressed value:
  - 31-bit small integers inline;
  - everything else a 32-bit heap offset;
  - doubles that are not small integers boxed (Hermes's `SmallHermesValue`, V8's pointer
    compression).

  This roughly halves property and element memory. Arrays of doubles keep raw `f64` elements
  (elements kinds), so numeric arrays never box.
- **One GC heap for everything the program can reach.** Strings, `BigInt`s, environments,
  closures, property storage, element storage, shapes and feedback all become cells in the
  heap. That removes `Rc` and nearly all per-object `malloc`. Compiled bytecode stays off-heap
  in compact, shareable buffers.
- **Generational collection.** A bump-allocated nursery is evacuated into a non-moving
  mark-region (Immix-style) old space, with opportunistic compaction of fragmented regions.
  Stores go through a write barrier that the heap API enforces: slots cannot be written except
  through it.
- **Variable-length bytecode with lazy feedback.** One-byte opcodes and one-byte operands, with
  wide prefixes. Feedback (inline caches) is allocated only once a function gets warm, so code
  that runs once never pays for caches.
- **Quickening.** Generic instructions rewrite themselves into specialized forms once they
  observe their operands, and fall back when a guard fails, as in CPython 3.11+'s specializing
  interpreter.
- **Native-first DOM bindings, generated from declarations.** The hot DOM surface becomes
  native functions generated from WebIDL-like declarations, on `bmux_js`'s native ABI.
  `bmux_web_api` keeps an engine trait only while QuickJS still exists.
- **Realm snapshots.** Intrinsics plus the DOM prelude are serialized at build time into an
  image embedded in the binary. A new document maps its immutable part, shared read-only
  across every document in the process, and copies the small mutable part.
- **Retained, layered display lists.** Scrolling moves a layer; it does not repaint the
  document. Paint and hit testing cost grows with what is visible.
- **Unsafe code stays confined.** The heap, the value encoding and the interpreter's register
  access need `unsafe`. It lives in `heap/`, `value.rs` and the dispatch loop, with documented
  invariants, Miri tests of the safe wrappers, and a bytecode verifier that proves register
  bounds before code runs. Nothing else in the crate uses `unsafe`.

## Track J0: measurement first

Every later phase is judged by these numbers, so they come first.

- **Comparison harness.** `bench_engines` drives the external engines from the comparison set
  through their command-line hosts (nix-pinned where packaged, otherwise a documented local
  path) on the same workload files. Page gates already run on QuickJS and `bmux_js`, and keep
  doing so.
- **Stable metrics.** The development machine is noisy, so gates record:
  - instruction counts (`perf stat -e instructions` / callgrind);
  - allocator call counts (a counting global allocator in benches);
  - peak and private RSS.

  Wall time is reported but not gated on. A committed baseline fails a bench run that regresses
  instructions or allocations by more than 3%.
- **Profiles on demand.** One command produces a page profile grouped by subsystem: parse,
  compile, dispatch, property access, native calls, GC, DOM, layout.
- **Coverage.** Workloads cover the shapes pages actually have:
  - JSON-heavy;
  - string-building;
  - closure-heavy (React hooks);
  - class-heavy;
  - array-functional (`map` / `filter` / `reduce`);
  - DOM-heavy (TodoMVC, a virtual-list scroller);
  - regexp-heavy (markdown renderers).

## Track J1: heap and object model (the foundation)

Everything else builds on this, so it goes first. Steps, each landing green on test262 (normal
and GC stress) and the page gates:

1. **Variable-size cells.**
   - A segregated-size-class allocator over 256 KiB regions, with bump allocation within lines.
   - `Gc` becomes a 32-bit offset into a reserved heap range (up to 32 GiB of address space, at
     8-byte granularity), instead of an index into 88-byte cells.
   - Cells carry a 4-byte shape-or-kind header plus 4 bytes of flags and size.
   - Mark-sweep stays the collector for now.
2. **Strings and `BigInt`s become cells.**
   - One-byte (Latin-1) and two-byte (UTF-16) representations.
   - Ropes and substring slices; hashes cached in the cell.
   - Atoms are interned string cells.
   - Array-index keys never go through the atom table.
   - `Rc` disappears from the value representation, along with the reference-count traffic on
     every register copy and the `unsafe` that supports it.
3. **Inline slots and slack tracking.**
   - Objects get inline property slots sized from their allocation site's history (V8's slack
     tracking), with an overflow cell for extra properties.
   - Prototypes move into the shape, so a prototype-chain check is one shape comparison.
   - Validity cells let a cache depend on the prototype chain staying unchanged.
4. **Environments, closures, argument objects and property storage become exact-size cells.**
   - No `Vec` and no `Box` remain in the object graph.
   - `arguments` and rest arrays are materialized only when the code uses them.
5. **Compressed slots and elements kinds.**
   - Heap slots switch to the 4-byte value.
   - Elements kinds: small-integer, double and generic elements, each in packed and holey
     variants.
   - Typed arrays and `ArrayBuffer` stores sit outside the GC heap, owned by their cell.
6. **Write barrier, then the generational nursery.**
   - The barrier first: card marking for old-to-young stores, enforced by the slot API.
   - Then a copying nursery of 256 KiB–2 MiB, adaptive to the survival rate.
   - Then promotion into the mark-region old space.
   - Native code keeps using `RootTable` / handle scopes, so moving objects is invisible to it.
7. **Compaction and pacing.**
   - Opportunistic evacuation of fragmented regions during full collections.
   - Collection pacing driven by the survival rate and an optional memory-pressure signal from
     the host (a background tab collects and shrinks).
8. **Cell relocation** (the prerequisite for evacuation in steps 6–7 and for restoring a realm
   image in J5).
   - A fix-up visitor, `relocate_cell`, rewrites the few raw addresses a cell holds (its
     `SlotVec` and `CellBox` pointers, `PackedSlot` accessor addresses, `EnvSlots`) when the
     cell moves or is restored. Property access keeps absolute pointers and pays nothing.
     Cage-relative pointers were rejected: they would add an indirection to every slot read.
   - Evacuation runs only at safepoints with no native frames on the Rust stack, so builtins
     keep plain `Gc` locals; other collections stay non-moving.
   - `ResolveRef`'s environment-index registers follow, and the private-element and host weak
     tables are re-keyed by cell rather than by address.
   - **Status:** `relocate_cell` and `adopt_regions` (immortal image regions) are done.
     Evacuation itself is deferred because measurement says it doesn't pay:
     - the shipped collector (step 6) is generational but non-moving, with a sticky mark bit
       and a remembered set, and it meets the pause targets without moving cells;
     - the cage is 1.0–1.7x the live cell bytes;
     - allocation is about 4% of splay's cycles;
     - on pages the cell heap is a tenth of process peak or less (mermaid: 8.7 MB of 79 MB).

     Revisit it when a workload shows fragmentation. Page peak memory is mostly outside the
     cell heap, and the work goes there instead (J1 step 9).
9. **Page peak outside the cell heap.**
   - Attribute every page's process peak by owner: compiled code and its tables and
     placeholders, element buffers, strings outside the cage, DOM and web API structures,
     style, layout and paint data, and allocator slack.
   - Cut the largest owners, with each lane taking its own subsystem.
   - Found so far:
     - whole-file font reads during indexing (10.4 MB transient, the peak on chart.js, d3 and
       mermaid);
     - about 2.4 KB per compiled regexp;
     - a second source copy in the code cache;
     - 80-byte string boxes for atoms;
     - doubling element buffers;
     - the parser arena's growth while compiling the prelude;
     - Intl installed on pages that never use it;
     - pointer tables in builtin statics (about 44 K relocations against about 12 K).

Exit criteria:

| measure | target |
| --- | --- |
| allocator calls from object storage per cold react run | near zero (from about 20 K); the cold run as a whole goes under 20 K together with the allocation-free front end (J2) |
| splay | at or below QuickJS in time and peak |
| page peak | at or below QuickJS (the G1 memory criterion) |
| GC pause on the mermaid page | median under 1 ms, longest under 5 ms (incremental marking is J8, only if this misses) |

## Track J2: bytecode v2 and the interpreter

Runs after J1 step 3, because it depends on the new object layout.

- **Encoding.**
  - One-byte opcode and one-byte operands, with `Wide` / `ExtraWide` prefixes, register-based
    (three-address, like Hermes and Lua, which means fewer instructions than an accumulator
    machine).
  - Target: an average of about 3.5 bytes per instruction, from 16.
  - Constant pools and jump tables are shared per script.
  - The code cache format changes and its version is bumped.
- **Verification.** A bytecode verifier runs at compile and code-cache load. It checks register
  bounds, jump targets, operand kinds and stack heights, so the loop can read registers without
  bounds checks.
- **Feedback.** Feedback vectors are allocated after a warm-up budget, then sized exactly per
  site kind: a property site, a call site, a binary-op type site, a keyed site.
- **Quickening.**
  - `GetNamed` becomes `GetOwnInline`, `GetOwnOverflow`, `GetProto`, `GetArrayLength`,
    `GetStringLength` or `GetMegamorphic`.
  - `Add` becomes `AddInt32` (overflow checked), `AddDouble` or `AddString`.
  - `Call` becomes `CallBytecodeExact` (pushes a frame with no argument adaptation),
    `CallNativeFast` or `CallBound`.
  - `Construct`, `instanceof`, `in`, `typeof x === "..."`, for-of over arrays and spread get
    the same treatment.
  - Each specialized form carries its guard and a miss counter that rewrites the instruction
    back to the generic form.
  - **As built:** code bytes stay read-only. Specialization lives in the per-function feedback,
    plus guards checked when each instruction runs, instead of rewriting instructions in place.
    That keeps compiled code shareable between runtimes (J5). "Protectors" for array iteration
    are identity checks on use rather than global cells, which keeps them free of pointer
    tables.
- **Protectors.** Global "nobody modified X" cells: `Array.prototype` iteration, array
  `Symbol.iterator`, `Promise.prototype.then`, `Object.prototype` element-free. They let
  for-of, spread, destructuring, `await` and the array builtins take fast paths with one check.
- **Superinstructions.** Picked from instruction-pair frequencies on the page gates, for example
  load-then-get-named, compare-and-branch, and increment-then-jump in loops.
- **Calls.**
  - Overlapping register windows: the caller's argument registers become the callee's
    parameter registers, with no copy.
  - Frames hold only what is live.
  - Generators and async functions move their frame to the heap only when they suspend.
- **Dispatch.**
  - The hot loop keeps `pc`, the register base and the frame in locals.
  - Handlers are tiny and the slow paths are out of line.
  - The loop is structured so handlers can move to tail-call threading the moment Rust's
    `become` is stable (J8).
- **Allocation-free front end.** A cold react run made 638 K allocator calls, measured with DHAT: 384 K from the parser and lexer, 87 K from the compiler, and only about 20 K from object storage. The front end therefore gets a bump-arena syntax tree, tree-free preparsing for lazily compiled functions, references collected while parsing, and one interning path from identifier tokens to atoms. Target: under 10 K allocator calls from the front end per cold react run.
- **Compiler throughput.**
  - The arena-allocated AST and the lazy parsing that already exist.
  - A single-pass register allocator.
  - No intermediate `Vec`s per expression.
  - Scanner fast paths for ASCII identifiers and one-byte sources.

Exit criteria:

| measure | target |
| --- | --- |
| compiled code on react | under 0.5 MB (from 1.9 MB) |
| workload geomean | at or below 1.0x QuickJS |
| compile workloads | at or below 0.6x QuickJS |

## Track J3: runtime paths and the embedding API

- **`Val` everywhere inside the engine.** `Value` remains only at the embedding edge.
  Ordinary-object `[[Get]]`, `[[Set]]`, `[[DefineOwnProperty]]`, `[[HasProperty]]` and key
  enumeration get descriptor-free fast paths; descriptors are built only for proxies, exotic
  objects and the reflective APIs that return them.
- **Handle-scoped embedding API.**
  - It replaces "every value the host touches is a `Rooted`": `Local<'scope>` handles live in a
    scope stack and are freed when the scope ends.
  - `Global` handles remain for long-lived references.
  - Native functions get `&[Val]` arguments straight from the caller's registers: no copy, no
    allocation for any argument count.
  - Property names are pre-interned `Atom`s, never `&str` at call time.
- **Builtins with fast paths for the common case:** array `push` / `pop` / `slice` / `indexOf`
  / `includes` / `map` / `filter` / `forEach` / `join`, `Object.keys` / `entries` / `assign`,
  `Function.prototype.apply` / `call` / `bind`, `JSON.stringify` on plain objects. Each keeps a
  spec-exact slow path.
- **Error stacks and unhandled-rejection tracking.** Both are needed for `console` output,
  `window.onerror`, `unhandledrejection` and debugging pages. Stacks are captured lazily (a
  compact pc list, symbolized on first read of `stack`).

## Track J4: strings, regexps, JSON, numbers

- **Strings.**
  - One-byte storage end to end (most page strings are ASCII).
  - Rope flattening into one-byte buffers where possible.
  - A string-builder fast path for `+=` in loops, and for `join` / template literals.
  - A number-to-string cache, and a single-character string table.
- **RegExp.** Reuse MoosicBox's owned `switchy_regex` (Thompson NFA, lazy and reverse DFA,
  one-pass DFA, Pike VM, bounded backtracker, SIMD literal prefilters) instead of a second
  engine:
  - factor it into a syntax-neutral core with front ends: the existing `regex`-1.x syntax
    (unchanged) and a new ECMAScript syntax with ECMAScript semantics (Canonicalize case
    folding, per-iteration capture reset, empty checks, `v`-mode sets, Annex B);
  - search UTF-16 code-unit and Latin-1 haystacks directly, not only UTF-8 bytes;
  - patterns with back-references or lookaround run on a spec-faithful backtracker; all
    others run in linear time, which also removes catastrophic backtracking on hostile pages.

  Target: the regexp workload at or below QuickJS.
- **JSON.**
  - `JSON.parse` scans one-byte input directly and predicts shapes from a key-sequence cache,
    so arrays of same-shaped objects build objects directly in their final shape.
  - `JSON.stringify` walks shapes rather than calling the generic key enumeration.
- **Numbers.**
  - Owned shortest round-trip double-to-string (Ryū-style) and string-to-double conversion.
  - The owned fdlibm-style math module noted in the README, so results are identical across
    platforms.

## Track J5: startup and memory per document

- **Realm snapshot.**
  - A build step (`build.rs` in `bmux_web_api`, using `bmux_js`'s serializer) runs the
    intrinsics setup and the DOM prelude, then serializes the heap image.
  - The image is embedded with `include_bytes!`, so it is self-contained with no files at run
    time.
  - Its immutable part (builtin function cells, shapes, prototype objects' frozen layouts, the
    prelude's bytecode) is mapped once per process and shared by every document.
  - Writes to a shared object copy it into the document's heap on first write, through the same
    write barrier.
  - New documents start in well under a millisecond and use only their own mutable part.
- **Order of work** (measured: a document in a warm process costs about 30 M instructions for
  scripts, against 6 M for the same page with scripts off).
  1. Per-code dirtiness for the code cache (done): only code a runtime compiled lazy
     functions in is serialized again when it drops.
  2. The prelude's compiled code shared between runtimes (needs read-only code: J2's feedback,
     quickened state and slack tracking moved out of `FunctionCode`), on a frozen atom base
     every runtime of the process starts from.
  3. An in-process image first: the first realm of a process is captured after the prelude's
     definitions stage and later documents restore it (a copy of its regions at the same
     offsets plus relocations; restored cells are old and immortal). Host natives become
     identifiers that read the document's state from a per-realm slot, and the prelude splits
     into definitions and a per-document attach stage. Build-time embedding (`build.rs`, off
     by default) only for cold command-line startup, if measured worthwhile.
  4. Sharing the image's pages between documents only if a later design keeps image cells
     free of raw pointers (relocation fix-ups dirty the pages), with image marks in a side
     bitmap. Until then each document gets its own copy.
- **Lazy builtins.** Builtin function objects that are not in the snapshot's hot set are
  created on first access.
- **Bytecode flushing.** In long-lived tabs, functions that have not run for a while drop their
  bytecode and feedback, and re-compile on demand (the lazy-function machinery already exists).
- **Memory pressure.** The host (trowser's tab manager) can ask a background document to
  collect, flush bytecode and clear feedback. This is configurable per tab policy.

## Track J6: the web bridge

- **Binding declarations.** Interfaces, attributes, operations and argument conversions are
  declared once in a WebIDL-like Rust table or macro. A generator emits `bmux_js` native
  functions that use:
  - pre-interned names;
  - typed argument conversion;
  - host objects whose internal slot holds the `NodeId`;
  - a per-node wrapper cache, so the same node always yields the same object without a lookup
    table in JavaScript.
- **Native hot paths.** The profiled hot DOM surface moves from `prelude.js` to native
  bindings: tree mutation, attributes, `classList`, `style`, `textContent` / `innerHTML`, event
  dispatch, the query selectors, `getBoundingClientRect`. What stays in the prelude is cold or
  JavaScript-natural (polyfill-like code, small glue), and it lives in the snapshot anyway.
- **QuickJS.** The QuickJS adapter keeps the existing generic trait until G1 passes. Then
  QuickJS, `rquickjs` and the trait's generic layer are deleted, and `bmux_web_api` targets
  `bmux_js` directly.

Exit criterion: the DOM-heavy workloads (TodoMVC, the virtual-list scroller) spend under 15% of
script time in binding code, measured by the J0 profile.

## Track J7: conformance and robustness

- **test262.**
  - Stays at or above QuickJS at every step.
  - The vendored subset grows to ES2025 and later features as they land: `Float16Array`, the
    `Set` methods, iterator helpers, `Promise.try`, RegExp modifiers and duplicate named
    groups, `Array.fromAsync`.
  - The current known gaps (README) are closed.
- **Intl.**
  - An owned, minimal `Intl` (`NumberFormat`, `DateTimeFormat`, `PluralRules`, `Collator`,
    `Segmenter`, `RelativeTimeFormat`), because pages and frameworks use it constantly.
  - Locale data is generated from CLDR into compact tables.
  - The `en` data is built in; other locales come in a feature-gated data crate.
- **Fuzzing.**
  - A differential fuzzer (in-tree, dependency-free generator) runs random programs on
    `bmux_js` and QuickJS (later V8 `--jitless`) and compares outputs.
  - A GC-stress fuzzer collects at every allocation.
  - A bytecode-mutation fuzzer runs against the verifier.
- **Full test262, later.**
  - Today's gate is a curated, vendored subset (about 29.7 K tests). It leaves out features not
    implemented yet, sampled generated families, and tests needing host hooks.
  - Vendoring 100% of the corpus and hill-climbing on it waits until all of these hold:
    - the subset passes cleanly;
    - the performance targets against QuickJS are met;
    - the trowser work is done;
    - the bmux libraries are in good, usable shape.
  - No lane starts it before then.
- **Bounded native loops.**
  - Every native loop whose trip count comes from script (array lengths, repeat counts,
    spread, `apply`) charges the step budget and checks the interrupt, the deadline and the
    heap bound.
  - Before this, `[...a]` with `a.length = 2**32 - 1` grew without bound, and the
    differential fuzzer found it.
  - The fuzzers run every program under heap, step and wall-clock limits.
- **Symbol collection and id reuse.** Atoms and shapes get generation-tagged ids, so freed ids
  can be reused safely.

## Track J8: beyond the switch

- **Tail-call threaded dispatch.** Rust's `become` (explicit tail calls), behind a feature
  until it is stable. Each handler tail-calls the next one, so there is no central loop branch.
- **Incremental marking**, only if J1's pause targets miss on real pages.
- **A JIT decision.** Whether an optional, feature-gated baseline JIT is worth building for
  G3's hot-loop workloads, after J1–J7 land and the gap is measured.

## Track S: scrolling and paint at any page size

This track runs in parallel with the J tracks; it touches `bmux_paint`, `bmux_layout`'s tree
and `bmux_html`'s native backend.

1. **Layered display lists.**
   - `bmux_paint::build` produces a list partitioned into layers: the root scroller, each
     scroll container, and fixed and sticky boxes.
   - Items sit in layer coordinates.
   - Scrolling changes only a layer's offset: no `rescrolled` re-flattening and no rebuild.
2. **Spatial index per layer.** Items are bucketed by block position (row bands), so culling to
   the viewport plus overscan is O(visible).
3. **Tiled cell projection.**
   - Each layer projects onto cached cell tiles (for example 64-row bands).
   - A scroll composites cached tiles and projects only newly exposed ones.
   - Compositing applies clips and z-order between layers.
4. **Retained and incremental lists.**
   - Display items are keyed by fragment.
   - A relayout (which already rebuilds only the changed subtrees) splices only the changed
     subtrees' items, and invalidates only the tiles their old and new bounds cover.
5. **Hit testing and script geometry.** Both go through the same layer index. Offsets are
   applied at query time.
6. **trowser.** When the root layer moves by whole rows, the server sends a scroll delta, and
   the client shifts existing terminal lines (scroll regions) and draws only the exposed rows.
   VisualFrame bands already carry deltas; this adds a "shift" band.

Exit criteria:

| measure | target |
| --- | --- |
| engine work per scroll step on a 20 000-element page | under 1 ms (from about 100 ms) |
| scroll step on bmux.dev/docs | under 0.2 ms |
| relayout after a small DOM change | cost grows with the changed subtree |

**Status:** items 1–6 are done. Also done:
- the root row window (protocol 13);
- progressive and parallel layout;
- `content-visibility`, with spec relevance, containment, remembered sizes and the state
  event;
- CSS counters;
- deferred display lists.

Windowed pages relayout in 0.2–2 ms.

Next steps:
7. **No eager whole-document snapshot.**
   - Whole-document queries (find, focus order, anchors, links, print, the accessibility
     export) run lazily over the display list and fragment tree, and project only what they
     return.
   - `full_snapshot` becomes a versioned, band-on-demand API in `bmux_html_models`.
   - Target: whole-document queries on a 20 000-element page cost close to the windowed
     relayout.
   - This replaces the earlier "whole-document new-width step under 40 ms" goal. Every
     consumer lays out against a root window, and the measured floor of eager whole-document
     work was layout plus projection, about 160 ms.
8. **Layout speed at a new width.**
   - Instrument the layout stages.
   - Raise shaping-cache hit rates, and cache line-break opportunities per text node.
   - Cut the roughly 310 K allocations per 20 000-node layout several-fold.
   - Target: well under 40 ms per new-width layout of 20 000 nodes.

## Track R: remaining gaps

- **bcode plugin fixtures in the nix shell.** `package-plugin.py` reads plugin metadata by
  `dlopen`-ing the library from Python, which breaks when the library links against a newer
  glibc than nix's Python.
  - Fix: write the metadata into a dedicated ELF / Mach-O / PE section at build time, and read
    it with a small Rust tool in bmux, so no plugin code is loaded to package it.
  - Tests that need `/usr/bin/true` or `yt-dlp` resolve tools through `PATH` and skip cleanly
    when a tool is absent.
- **trowser drive runs restore an old tab.** When drive scripts run back to back on one
  profile, an opened URL must take focus over restored tabs. Drive scripts also get a fresh
  profile per run.
- **PNG encoding.** `switchy_deflate` gets a real LZ77 matcher (hash chains, lazy matching) and
  dynamic Huffman blocks, plus a PNG filter heuristic. Target: parity with `miniz` on size and
  speed.
- **Layout.**
  - A fragmentation architecture (fragmentainers) shared by multicol, pagination and print.
  - Orthogonal writing modes on top of the existing logical-axis layout.
- **CSP.** Reporting (`report-to` / `report-uri`, `securitypolicyviolation` events) and the
  remaining directive gaps.

## Track B: release build flavours (speed or memory)

The user decided this on 2026-12-23. Release builds are a choice of flavour, set at build time:

| Flavour | What it does | Measured effect |
| --- | --- | --- |
| `speed` (default) | PGO: an instrumented build, a training run over the page set, then a build that uses the profile | −11 to −14% instructions, −10 to −20% cycles on pages; executable residency unchanged (~10 MB) |
| `lean` | Hot-code ordering: a callgrind training run, then an lld symbol-ordering relink | −2.7 MB resident executable (7.3 MB mean, at or below QuickJS); speed unchanged |
| `plain` | An ordinary release build | Baseline |

- **Building it.**
  - One entry point: a script, and the nix packages, taking `--flavour speed|lean|plain`.
  - trowser and bmux binaries both use it.
  - The flavour is recorded in `--version` output and in `trowser doctor`.
- **Robustness.**
  - Any missing piece falls back to `plain` with a clear warning: `llvm-profdata`, a failed training run, or an empty or mismatched profile.
  - A stale profile or ordering file never breaks a build.
  - The training uses the same cargo profile settings as the final build, or the profile matches nothing.
- **CI.** Release workflows build `speed` by default. A check confirms the profile was applied (profile-use found functions) rather than silently dropped.
- **Later.** Find why profile-optimized code grows from 4.3 MB to 7 MB. If that's curbed, a `speed` + ordering combination could give both wins (about 7.5 MB).

## Track T: a `bmux js` REPL and script runner

bmux_js is a library only today. It has no binary of its own, and is driven through trowser,
the test262 runner, the benches and the fuzzers. Near the end of the plan it gets a direct
way in:

- **`bmux js` subcommand in the bmux CLI.**
  - `bmux js` starts an interactive REPL.
  - `bmux js run FILE [ARGS…]` runs any JavaScript file, in the spirit of `bun run`. `bmux js
    FILE` is shorthand for it.
  - `bmux js -e CODE` evaluates one expression.
- **`bmux js run`: a runtime for arbitrary scripts.**
  - ES modules and classic scripts, decided by extension (`.mjs` / `.cjs`) or by
    `package.json` `"type"`.
  - File module loading: relative and absolute `import`, `import.meta`, dynamic `import()`, and
    JSON modules.
  - Package resolution later, in steps:
    - `node_modules` lookup and `package.json` `exports` / `main`;
    - `require` for CommonJS.
  - A host API set grown by need, starting with:
    - `console`, timers and `queueMicrotask`;
    - `process.argv`, `process.env`, exit codes;
    - `fetch` (switchy networking), `TextEncoder` / `TextDecoder`, `URL`, `structuredClone`;
    - a small file-system and path API.
  - Node API compatibility (`node:fs`, `node:path`, …) is a non-goal at first. It's added as a
    thin layer only where real scripts need it.
  - Uses the code cache across runs (keyed by file content), so repeat runs start warm.
- **REPL basics.**
  - Line editing and history; multi-line input that continues while a statement is incomplete.
  - Results printed with a readable inspector for objects, arrays, Maps, errors and stack
    traces.
  - Top-level `await`, and the job queue drained after each input.
  - Built from bmux_tui components where that fits.
- **Host.**
  - A small console and timers host, kept separate from the web prelude.
  - An option to run with bmux_web_api's platform objects for trying DOM-free web APIs.
- **Engine knobs.**
  - Flags for the heap bound, GC stress, script profiling, and printing bytecode for a function.
  - The same flags as `RuntimeOptions`, so the REPL doubles as a debugging tool.
- **Tests.**
  - Scripted REPL sessions (`bmux drive`) and golden output for the inspector.
  - Exit codes for uncaught errors.
  - A corpus of real scripts and modules run under `bmux js run`, compared against node.
- **Later: `bmux_ts`, TypeScript support.**
  - A separate front-end crate that strips TypeScript's erasable syntax to JavaScript before
    bmux_js parses it: types, interfaces, generics, `as` / `satisfies`, type-only imports and
    exports.
  - Ideally it plugs into the existing parser as a syntax mode rather than a second parser,
    with source positions kept so errors and stack traces point at the `.ts` file.
  - Then the non-erasable features: `enum`, `namespace`, parameter properties, legacy
    decorators.
  - `bmux js run file.ts` works with no build step.
  - Type checking is out of scope; it's a separate, much larger project.

## Order and parallelism

Each lane runs as one agent, with isolated worktrees and the shared brief:

| lane | work | depends on |
| --- | --- | --- |
| 1 | J0, then J1 steps 1–7 | — (J0 is short) |
| 2 | Track S | — |
| 3 | J4 regexp engine and number conversions | — (self-contained modules) |
| 4 | J7 Intl and ES2025 builtins | rebase onto J1 steps as they land |
| 5 | Track R | — |
| then | J2 | J1 step 3 |
| then | J3 | J1 step 4 |
| then | J6 | J3's handle-scope API |
| then | J5 | J2's code format and J1's final heap layout |
| near the end | Track T: `bmux js` REPL and `bmux js run` | J3's embedding API |
| after T | `bmux_ts` (TypeScript stripping) | Track T |
| done | G1 switch (trowser), Track B | G1 numbers |
| last | QuickJS removal after one release cycle, J8, full test262 | G1 switch |

Every lane follows the cross-repo workflow:

- rebase onto the remote `master`, with no merge commits;
- full validation in each repo;
- push only verified work;
- then follow the new revision in trowser and bcode.

The J0 metrics are recorded before and after every step, and the gate tables in
`packages/js/README.md` are kept current.

## Risks

- **Moving GC versus native code.** Any raw cell reference a native function keeps across an
  allocation becomes a bug once objects move. Mitigations:
  - the handle-scope API (J3) lands before the nursery (J1 step 6);
  - GC stress mode runs a moving collection at every allocation;
  - the borrow structure of the native ABI makes holding a raw reference across an allocation
    a compile error where possible.
- **Unsafe surface grows.** Mitigations: the confinement rule, Miri on the wrappers, the
  verifier, and the fuzzers in J7.
- **Snapshot coupling.** The snapshot format ties the binary to the heap layout. It is rebuilt
  at build time, so this is only a build-time cost, and a version check rejects stale images.
- **G3 may not be reachable without generated machine code.** If tail-call dispatch is not
  enough, the JIT decision in J8 is where that gets settled.

## Open questions

- An optional baseline JIT for G3 (J8): decide after J1–J7, with numbers.
- Process-per-site isolation (engine-plan.md) interacts with the shared snapshot space. In
  processes, the shared image becomes a shared read-only memory mapping. The design stays
  compatible with that, but nothing in this plan depends on it.
