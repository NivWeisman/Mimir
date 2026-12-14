# Mimir code review — December 2026

> **Status: all findings addressed in v0.7.51.** Review of `main` at v0.7.50
> (commit `fd3a233`, after the slang v12.2 upgrade). Every fix ships with a
> regression test that fails on v0.7.50 (unit tests named `regression_*`,
> plus new cases in `tests/test_regressions.py`). Scope notes: C2 uses
> `block_in_place` rather than `spawn_blocking` (see C2); E2's symbol nesting
> is iterative, but serialising the nested result is still depth-proportional
> (fine for real declaration nesting).

Scope: every crate's non-test source (`mimir-server` services and handlers,
`mimir-slang` client, `mimir-syntax` walkers, `mimir-core` position math),
the slang sidecar's request loop, plus a grep pass for panics, recursion,
lock discipline and duplication. The June 2026 review
([code-review-2026-06.md](./code-review-2026-06.md)) and the September fixes
(v0.7.49 regression suite) were taken as the baseline; nothing below repeats
a finding from either.

Findings are grouped by category and ordered by severity within each group.
Line numbers reference v0.7.50.

---

## A. Bugs

### A1. Mutually-including headers via `..` hang workspace indexing

`crates/mimir-server/src/includes.rs:201` (`expand_includes`) dedups the
BFS on the resolved path *as joined*. `a/x.svh` including
`"../b/y.svh"`, which includes `"../a/x.svh"` back (legal with include
guards), resolves to `a/../b/y.svh`, then `a/../b/../a/x.svh`, then … — a
new spelling every round, so the visited set never matches and the BFS
never terminates. Hydration runs on a blocking thread, so the symptom is a
workspace index that never finishes plus unbounded memory growth.

**Fix:** dedup on the lexically normalised path (the same
`normalize_lexically` the project loader already uses), and prefer the
normalised spelling when it names a readable file so the index URLs match
the editor's.

### A2. Rename accepts any new name and renames system tasks

`backend.rs:2459` (`rename`) applies `params.new_name` verbatim: an empty
name, `foo bar`, `1abc` or a keyword (`class`) is spliced into every
occurrence across the workspace, breaking the code. `prepare_rename`
(`backend.rs:2417`) and `rename` also accept `system_tf_identifier`s, so
renaming `$display` rewrites every call in the project.

**Fix:** validate the new name as an SV simple identifier that is not a
reserved keyword (reply `InvalidParams` otherwise), and refuse system
task/function names in both `prepare_rename` and `rename`.

### A3. Watched-file delete leaves the deleted file compiling, and wipes open buffers

`backend.rs:1912` (`did_change_watched_files`, `DELETED`):

- the closed-file disk cache is not evicted, so a deleted project file keeps
  being sent to slang with its old text until something else clears the
  cache;
- the workspace index entry is evicted even when the file is open in the
  editor, whose buffer is authoritative (the `CHANGED` branch already
  skips open files).

### A4. Re-hydrating one changed file overwrites open buffers it includes

`backend.rs:607` (`rehydrate_single_file`) uses `hydrate_paths`, which
follows the `` `include `` chain, and writes every result into the
workspace index. An included header that is open with unsaved edits has its
index entry replaced by the on-disk parse. Initial hydration
(`hydrate_workspace_index`) already skips open URLs; this path doesn't.

### A5. External changes to closed files never re-run slang

A closed project file changed on disk (`git pull`, a generator, another
editor) is evicted from the disk cache and re-indexed, but no elaborate is
scheduled, so slang diagnostics stay stale until the user next types. Same
for a deleted file.

**Fix:** schedule an elaborate after handling `CREATED` / `CHANGED` /
`DELETED` for source files (once per batch).

### A6. A stale or failed re-parse still publishes its diagnostics

`backend.rs:299` (`reparse_and_publish`) publishes unconditionally. When a
newer edit landed mid-parse (`revision` changed) the result is stale; if a
newer re-parse overtakes it (it can, after the parse, on the config/doc
locks), the stale list replaces the fresh one in the editor. When the parse
itself failed, it publishes an empty list and wipes the last good
diagnostics — the opposite of the "keep last-known-good" policy the same
function documents for the tree.

**Fix:** publish only when this parse's revision is still the live one.
(`reparse` now returns what to publish; `reparse_and_publish` is a thin
wrapper.)

### A7. AST freshness check can be fooled after close + reopen (ABA)

`DocumentState::revision` restarts at 0 on every `did_open`
(`backend.rs:145`), and `SlangAdapter::fresh_ast` (`slang_adapter.rs:424`)
compares it with the revision recorded at compile time. Edit a file to
revision *n*, let a compile record *n*, close without saving, reopen and
make *n* edits before the close-triggered recompile lands: the AST compiled
from the discarded text is reported fresh, and position-based features
answer from the wrong text.

**Fix:** draw revisions from one process-wide monotonic counter so a
revision is never reused, and track "never edited since open" explicitly
for the compiled-from-disk case.

---

## B. Robustness

### B1. A crashed or hung sidecar is never restarted

`crates/mimir-slang/src/client.rs:604` (`Client`) spawns the compile and
expand sidecars once. After a crash (`Closed` / `Io`) every later request
fails immediately; after a timeout the hung process keeps the connection
and every later request queues behind it for another 300 s. Either way all
slang-backed features are dead until the editor restarts the server, and
nothing tells the user. (June's B1 shipped the deadlines but explicitly
left respawn as a follow-up.)

**Fix:** keep the spawn recipe in the client; when a request fails with a
terminal error or a timeout, kill that sidecar and spawn a fresh one before
the next request (lazily, so a deterministic crash costs one spawn per
debounced compile, not a loop). Log the restart at `warn`.

---

## C. Performance

### C1. Every open/close throws away the whole closed-file disk cache

`did_open` (`backend.rs:1748`) and `did_close` (`backend.rs:1803`) call
`clear_closed_file_cache`, so the next compile re-reads *every* project file
from disk (hundreds on a UVM bench) because one file changed state. Only
the file that moved needs eviction: an open buffer overrides the cache
anyway, and external edits to other files arrive through
`didChangeWatchedFiles`, which already evicts per path.

### C2. Interactive parses run on the async runtime

`TreeSitterProvider::parse` (`parse_provider.rs:69`) runs the tree-sitter
parse, diagnostics collection and symbol indexing inline on a tokio worker.
On a large file that is tens of milliseconds of CPU per keystroke on a
runtime thread, stalling other handlers scheduled on it. Hydration already
uses `spawn_blocking`.

**Fix:** `tokio::task::block_in_place` on the server's multi-thread runtime,
so tasks queued on the busy worker move to another thread. Not
`spawn_blocking`: its extra await point let a request sent right after an
edit (outline, semantic tokens) be served from the pre-edit tree — or,
right after `didOpen`, from no tree at all; three existing end-to-end
regressions caught that when it was tried.

### C3. "Cheap" `SyntaxTree` clones copied the whole source text

`mimir_syntax::SyntaxTree::source` (`parser.rs:56`) was a `String`, so the
clone every cache read hands out copied the full file. References and rename
clone *every* workspace tree (`backend.rs:459`), i.e. the whole workspace's
text — UVM included — per request; each keystroke cloned the tree twice
more. The doc comment claimed the clone was cheap.

**Fix:** `source: Arc<str>`.

---

## D. Duplication

### D1. Two slang input hashers that disagree

`SlangService::hash_inputs` (`slang_service.rs:361`) and
`expand_input_hash` (`client.rs:492`) hash the same request fields, but the
first omits `single_unit` and `timescale` — a config change touching only
those is masked today only because project reload also resets the hash.
One shared hasher in `mimir-slang` (next to the protocol types) removes the
drift.

### D2. Redundant second identifier scan in `callee_at`

`ast_features.rs:854-874` walks back over the callee identifier twice
(`id_end` loop, then an identical `name_start_idx` loop bounded by the
first). The second loop can never move further than the first.

---

## E. Architecture-rule violations (per CLAUDE.md)

### E1. `inlay_hint` handler holds ~150 lines of resolution logic

`backend.rs:2996` contains the full call-site → symbol routing (slang ref
map, `this` / `super` / `new` / receiver resolution, same-file then
workspace fallback). CLAUDE.md: handlers are coordinators; this belongs in a
service module (`inlay_features`).

### E2. Recursive symbol nesting

`lsp_convert::nest_symbol_subtree` (`lsp_convert.rs:388`) recurses once per
nesting level. Depth is bounded by declaration nesting rather than
expression depth, but CLAUDE.md's rule is "no recursive tree walkers"; an
explicit stack costs nothing.

---

## Clean bills of health

`mimir-core` position math (clamping, UTF-16), the `pending_edits` replay
model, `ElaborateService` debounce / commit / gate logic, the slang
connection's framing resync and stale-response drain, the sidecar's
request loop (exception containment, lossy UTF-8 dump), `workspace_index`
presence bookkeeping, `format.rs` subprocess handling.

## Suggested priority

1. **A1, B1** — hang / permanent loss of slang features.
2. **A2–A7** — wrong results.
3. **C1–C3** — latency on large benches.
4. **D, E** — hygiene.
