# agyrs Tool Routing Rules (Windows Code-Only Profile)

Default to Antigravity built-in tools (`read_file`, `edit_file`/`write_file`) for routine single-file reads/edits and single queries, and run all builds, tests, formatting, and Git writes in the host shell (`run_command`). Route to `agyrs` (`mcpServers.agyrs`, prefix `agyrs_agyrs`) **only** in these 3 high-leverage scenarios:

1. **Batch/fuzzy search & large-file slicing**: Run `2+` parallel queries (`text`/`regex`/`glob`/read-only `git`) or `fuzzy` path lookup via `batch_search` (triage wide scans with `summary`/`count` + `enclosing` before `content`). Inspect `>800`-line or unfamiliar files via `quick_outline` → `read_slices` (capture 12-hex `rev` and use `skeleton_fallback` on large spans). On `[full output spilled ...]` hints, read ranges of the spilled file with built-in `read_file`.
2. **Multi-file atomic refactors & unified rollback**: Use `apply_edits` (`best_effort: false`; omit `verify`, `verify_cwd`, and `format`) for `>=2` file edits, renames/deletes, `replace_symbol`/`insert_symbol`, CAS `expected_rev`, or `syntax_check: "strict"`; use `rename_symbol` (lazy LSP + CAS commit; omit `verify` in code-only mode) for semantic cross-file symbol renames. Use `checkpoint` for cross-step undo across `apply_edits`, `rename_symbol`, and built-in edits (never call mutating tools in Plan Mode; recover via `[effects: ...]`).
3. **Deep code intelligence & LSP/host CLI**: Use `analyze` (`diff_impact`, `dep_graph`, `affected_tests`, `symbol_refs`, `repo_map`, `pack_context`, `diagnostics`, `semantic_refs`) for static blast radius, context packing, and lazy LSP checks; run `agyrs lsp` to control/inspect LSP servers, and run all builds, tests, formatting, and authorized Git writes in the host shell (standalone `agyrs verify` remains available via CLI).

## Guardrails

1. Read the injected `SessionStart` snapshot before running `ls` / `git status` (extract `CLI:` executable path for CLI calls).
2. Omit `cwd` when a single workspace is active (if the host reports no roots and a call fails with `'cwd' is required`, retry with the absolute workspace root); pass absolute `cwd` for multi-root, shared-server multi-workspace, cross-dir, or explicit external targets.
3. Never claim exhaustive coverage when `[incomplete scan: ...]` is reported.
4. Load `agyrs-code-intel` / `agyrs-edit-shell` on demand for detailed schemas, options, and recovery tables.
