---
name: agyrs-recon
description: Read-only codebase recon via agyrs (snapshot, batch_search, quick_outline, read_slices, CLI diff-impact/dep-graph/refs/repo-map/pack). Use before unfamiliar edits or refactors.
---

# Codebase Recon & Blast-Radius Mapping (`agyrs`)

## 4-Step Recon Protocol

### 1. Orient Once
- **MCP**: Read the injected `SessionStart` snapshot already in context. **CLI**: Run `agyrs snapshot [DIR]`.
- Extract language/tooling, scripts, layout, and dirty Git files; skip redundant `ls`, `find`, `git status`, or manifest reads.

### 2. Broad-to-Narrow Discovery
- Pack 2–6 independent probes into **one** `batch_search` call (e.g. `kind: "directory"` + `max_depth: 2` for layout, `with_stats: true` for file line counts, and `output_mode: "summary"` / `"count"` for hit distribution before pulling `"content"`).
- Combine `count` with `enclosing: true` for per-file top symbol hit counts; narrow noise with `glob` exclusions (`"*.ts,!*.test.ts,!tests/"`), `file_type`, `case_sensitive: false`, or `max_depth`. Pass `include_ignored: true` only when intentionally inspecting generated/build output.

### 3. AST-Guided Navigation
- Read a whole file with `read_file` when its size is known to be `<=800` lines and you need the full contents. Read a known line range directly with `read_slices` or ranged `read_file`. For files of unknown length, search for the symbol or request an outline first.
- To edit a short definition, search with `definition_body: true` in content mode. Use the returned body and `rev`, or follow its `read_slices` locator. `exclude_tests: true` skips conventionally named test files and directories. Inline Rust test modules in production files remain searchable.
- **Unfamiliar dirs & large files (`>800` lines)**: Pass dirs to `quick_outline` / `agyrs outline <dir>` for a compact `names` surface map (up to 200 files; pass `kinds` or `view: "standard"` to narrow). For large files, pass `exported_only` + `signatures`, or narrow via `filter` / exact `symbols[]` (`-s`). If the outline reports files with omitted symbols, query those files in smaller batches or add a `filter`. Read exact bodies + edit `rev` hashes with `read_slices` / `agyrs read src/lib.rs:20-40 src/api.rs::Client::send`.
- `read_slices` accepts `symbols: ["Client::send", "Client::close"]` on one path. Add `kind` to disambiguate names. Multiple windows share the response budget. For a clipped symbol, pass the JSON object in `[resume slice: ...]` as the next `slices` entry. For `[resume request: ...]`, replay the object as the complete request. Compact hints use the original path, the returned line range and any indicated top-level `encoding`.
- **Symbol tracing**: Use `batch_search` / `agyrs search -w --enclosing <symbol>` with `enclosing_role: "def"|"ref"` and `exclude_comments`/`exclude_strings` (`--code-only`).
- **Architecture, refs & context packing**: Run CLI `agyrs dep-graph --direction deps <path>` (forward subgraph + focus-scoped cycles), `agyrs diff-impact --base main...WORKTREE` (merge-base through worktree with `[SIG CHANGED]` and callers), `agyrs refs <symbol> [--def-file <file>]` (AST definitions + import-ranked callers), `agyrs repo-map [--focus <path>|--diff]` (Personalized PageRank AST skeletons), and `agyrs pack <paths> --from-deps 1 --compress deps` (tree + token-estimated context bundle); all reuse the resident `--ipc` workspace index automatically.

### 4. Lock Blast-Radius Map Before Editing
Summarize before writing code:
- **Entrypoints & definitions** (`file:Lstart-Lend`), **callers/tests**, **locked edit scope**, and **the checks that exercise the affected behavior**.

## Coverage Honesty & Red Flags
- Never claim exhaustive coverage when `[incomplete scan: ...; matches are a lower bound]` appears (triggered by `>8 MiB` files, unreadable paths, non-UTF-8, or scan budgets): narrow `path`/`glob`, pass explicit `encoding`, or target an oversized file directly via `path: "<file>"` (`50 MiB` single-file cap).
- Never run unconstrained `output_mode: "content"` across a whole repo before checking hit volume with `summary`/`count`.
- Never page a `>800`-line file in 200-line chunks: run `quick_outline` once, then read symbol-bounded ranges.
- Never claim "no other callers" without a workspace-wide whole-word (`word_boundary` / `-w`) search including tests and configs.
- Keep recon strictly read-only until edit scope is locked.
