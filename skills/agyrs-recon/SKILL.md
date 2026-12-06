---
name: agyrs-recon
description: Token-budgeted codebase reconnaissance and blast-radius mapping using `agyrs` (MCP or CLI). Use when onboarding to an unfamiliar repository or module, tracing symbol definitions and references, or scoping affected files before planning a refactor or feature.
---

# Codebase Recon & Blast-Radius Mapping (`agyrs`)

Read-only workflow before planning or editing unfamiliar code. Works with **`agyrs` MCP** (preferred when loaded) or **`agyrs` CLI**.

## 4-Step Recon Protocol

### 1. Orient Once
- **MCP**: Read the injected `SessionStart` snapshot already in context. **CLI**: Run `agyrs snapshot [DIR]`.
- Extract language/tooling, scripts, layout, and dirty Git files; skip redundant `ls`, `find`, `git status`, or manifest reads.

### 2. Broad-to-Narrow Discovery
- Pack 2–6 independent probes into **one** `batch_search` call (e.g. `kind: "directory"` + `max_depth: 2` for layout, `with_stats: true` for file line counts, and `output_mode: "summary"` / `"count"` for hit distribution before pulling `"content"`).
- Combine `count` with `enclosing: true` for per-file top symbol hit counts; narrow noise with `glob` exclusions (`"*.ts,!*.test.ts,!tests/"`), `file_type`, `case_sensitive: false`, or `max_depth`. Pass `include_ignored: true` only when intentionally inspecting generated/build output.
- Shared deep directory prefixes auto-fold under `[Base: "<prefix>"]`.

### 3. AST-Guided Navigation
- **Files `<=800` lines**: Read in full in parallel via `read_file`.
- **Unfamiliar dirs & large files (`>800` lines)**: Pass dirs to `quick_outline` / `agyrs outline <dir>` for a compact `names` surface map (up to 200 files; pass `kinds` or `view: "standard"` to narrow). For large files, pass `exported_only` + `signatures`, or narrow via `filter` / exact `symbols[]` (`-s`). Read exact bodies + edit `rev` hashes with `read_slices` / `agyrs read src/lib.rs:20-40 src/api.rs::Client::send`.
- **Symbol tracing**: Use `batch_search` / `agyrs search -w --enclosing <symbol>` with `enclosing_role: "def"|"ref"` and `exclude_comments`/`exclude_strings` (`--code-only`).
- **Architecture & active diffs**: Use `dep_graph` (`direction: "deps"` parses only the forward subgraph; detects focus-scoped cycles) and `diff_impact` (`base: "main...WORKTREE"` covers merge-base through worktree with `[SIG CHANGED]` and callers).

### 4. Lock Blast-Radius Map Before Editing
Summarize before writing code:
- **Entrypoints & definitions** (`file:Lstart-Lend`), **callers/tests**, **locked edit scope**, and **narrowest `<15s` verify + full regression command**.

## Coverage Honesty & Red Flags
- Never claim exhaustive coverage when `[incomplete scan: ...; matches are a lower bound]` appears (triggered by `>8 MiB` files, unreadable paths, non-UTF-8, or scan budgets): narrow `path`/`glob`, pass explicit `encoding`, or target an oversized file directly via `path: "<file>"` (`50 MiB` single-file cap).
- Never run unconstrained `output_mode: "content"` across a whole repo before checking hit volume with `summary`/`count`.
- Never page a `>800`-line file in 200-line chunks: run `quick_outline` once, then read symbol-bounded ranges.
- Never claim "no other callers" without a workspace-wide whole-word (`word_boundary` / `-w`) search including tests and configs.
- Keep recon strictly read-only until edit scope is locked.
