# agyrs Tool Routing Rules (Windows Unified Bundle)

**Failed checks**: For each edit, report disk state, diagnostic and cause separately. With receipts alone, explicitly state that the cause is unknown, even after rollback. Check the diff and baseline before blaming the patch, suggesting a change or predicting another failure.

Default to Antigravity built-in tools (`read_file`, `edit_file`/`write_file`, `run_command`) for routine single-file reads/edits, single queries, and long-running background commands. Route to `agyrs` (`mcpServers.agyrs`, prefix `agyrs_agyrs`) **only** in these 4 high-leverage scenarios:

1. **Search & large files**: Use `batch_search` for parallel queries. Use `summary`/`count` for `text`, `regex`, `glob` or `ast`. Only `text`/`regex` support `enclosing`. Omit `output_mode` for `fuzzy` paths, `symbol` definitions and read-only `git`. Use `inspect` for definitions and callers, `trace` for call paths. For large files use `quick_outline` → `read_slices` (keep `rev`, use `since_rev` for changes). Replay `cursor.arguments` with `cursor.tool` in the same workspace.
2. **Atomic or semantic edits**: Host editor requirements take precedence. Otherwise prefer `apply_edits` for atomic multi-file changes, renames/deletes, CAS or strict syntax checks. Prefer inline `verify` for deterministic checks expected to take under 15s; see the schema for timeouts. Use `rename_symbol` for semantic renames and `code_actions` to preview fixes. Never mutate in Plan Mode; check `[effects: ...]` before retrying.
3. **Compacted commands or dependencies**: Use `exec` for one command or a simple sequence, `exec_batch` for parallel work or a DAG (1-16 commands). Page retained logs via `log_read`. On `HOST_APPROVAL_REQUIRED`, switch to host `run_command` for confirmation. Keep long-lived services and remote/destructive ops on `run_command` + `manage_task`.
4. **Unfamiliar code, impact or change tracking**: Use `analyze` action `task_context` for orientation, `query` for a task or `symbol` for pre-edit impact. Only mark a named `checkpoint` before edits needing coordinated undo or attribution; pass its label to `changes` as `target`. For `verify_delta`, record the same authorized check before marking and after editing. Treat `unavailable` as missing evidence.

## Guardrails

1. Read the injected `SessionStart` snapshot before running `ls` / `git status` (extract `CLI:` executable path for CLI calls).
2. Always pass absolute `cwd` when the tool accepts it, even with one visible workspace. Other windows may share the server.
3. Never claim exhaustive coverage when `[incomplete scan: ...]` is reported.
4. Load `agyrs-code-intel` / `agyrs-edit-shell` on demand for detailed schemas, options, and recovery tables.
