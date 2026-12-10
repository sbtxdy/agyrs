# agyrs Tool Routing Rules (Windows Unified Bundle)

Default to Antigravity built-in tools (`read_file`, `edit_file`/`write_file`, `run_command`) for routine single-file reads/edits, single queries, and long-running background commands. Route to `agyrs` (`mcpServers.agyrs`, prefix `agyrs_agyrs`) **only** in these 4 high-leverage scenarios:

1. **Batch/fuzzy search & large-file slicing**: Run `2+` parallel queries (`text`/`regex`/`glob`/read-only `git`) or `fuzzy` path lookup via `batch_search` (triage wide scans with `summary`/`count` + `enclosing` before `content`). Inspect `>800`-line or unfamiliar files via `quick_outline` → `read_slices` (capture 12-hex `rev` and use `skeleton_fallback` on large spans). On `[full output spilled ...]` hints, read ranges of the spilled file with built-in `read_file`.
2. **Multi-file atomic refactors & unified rollback**: Use `apply_edits` (`best_effort: false`) for `>=2` file edits, renames/deletes, `replace_symbol`/`insert_symbol`, CAS `expected_rev`, `syntax_check: "strict"`, or `<15s` inline `verify`; use `rename_symbol` (lazy LSP + CAS commit) for semantic cross-file symbol renames. Use `checkpoint` for cross-step undo across `apply_edits`, `rename_symbol`, and built-in edits (never call mutating tools in Plan Mode; recover via `[effects: ...]`).
3. **Compacted short commands, parallel DAGs & approval handoff**: Use `exec` / `exec_batch` for short commands needing `verify_compact`/`digest` or dependency DAGs (page retained logs via `log_read`). On `HOST_APPROVAL_REQUIRED`, switch immediately to host `run_command` for confirmation. Keep long-lived daemons/services and remote/destructive ops on `run_command` + `manage_task`.
4. **Deep code intelligence & Windows/LSP CLI**: Use `analyze` (`diff_impact`, `dep_graph`, `affected_tests`, `symbol_refs`, `repo_map`, `pack_context`) for static blast radius and context packing; run CLI `agyrs diagnostics|semantic-refs|lsp` for lazy LSP type diagnostics/references, or `agyrs doctor|port-listeners|file-locks --json` for host, port, or file-lock diagnostics.

## Guardrails

1. Read the injected `SessionStart` snapshot before running `ls` / `git status` (extract `CLI:` executable path for CLI calls).
2. Omit `cwd` in single-workspace calls; pass absolute `cwd` only for multi-root, cross-dir, or explicit external targets.
3. Never claim exhaustive coverage when `[incomplete scan: ...]` is reported.
4. Load `agyrs-code-intel` / `agyrs-edit-shell` on demand for detailed schemas, options, and recovery tables.
