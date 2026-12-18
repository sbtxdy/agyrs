# agyrs Tool Routing Rules (Windows Unified Bundle)

**Failed checks**: For each edit, report disk state, diagnostic and cause separately. With receipts alone, explicitly state that the cause is unknown, even after rollback. Check the diff and baseline before blaming the patch, suggesting a change or predicting another failure.

Default to Antigravity built-in tools (`read_file`, `edit_file`/`write_file`, `run_command`) for short single-file operations. Use `agyrs` for unfamiliar or cross-file exploration, large search, transactional edits, dependency checks or batch commands.

1. **Explore** — For unfamiliar or cross-file tasks, start with `analyze` action `task_context` and a `query` to locate code, constraints and tests. Use `symbol` for pre-edit impact. Read known symbols with `inspect` (definition and callers) or `read_slices` (source). For files of unknown size, search or use `quick_outline` first. Read whole files only when known to be small.
2. **Search and read** — Use `batch_search` for parallel queries. Use `summary`/`count` for `text`, `regex`, `glob` or `ast`. Only `text`/`regex` support `enclosing`. Omit `output_mode` for `fuzzy` paths, `symbol` definitions and read-only `git`. Use `trace` for call paths. Keep `rev` for edits, `since_rev` for changes. Replay `cursor.arguments` with `cursor.tool` in the same workspace.
3. **Edit** — Host editor requirements take precedence. Otherwise prefer `apply_edits` for atomic multi-file changes, renames/deletes, CAS or strict syntax checks. Omit line numbers for a unique target. For repeated text, scope by `symbol` first. Prefer inline `verify` for deterministic checks expected to take under 15s. Use `rename_symbol` for semantic renames and `code_actions` to preview fixes. Never mutate in Plan Mode. Check `[effects: ...]` before retrying.
4. **Commands** — Use `exec` for one command or a simple sequence, `exec_batch` for parallel work or a DAG (1-16 commands). Page retained logs via `log_read`. On `HOST_APPROVAL_REQUIRED`, switch to host `run_command` for confirmation. Keep long-lived services and remote/destructive ops on `run_command` + `manage_task`.

Use a named `checkpoint` only for coordinated undo or attribution, then pass its label to `changes` as `target`. For `verify_delta`, record the same authorized check before marking and after editing. Treat `unavailable` as missing evidence.

## Guardrails

1. Read the injected `SessionStart` snapshot before running `ls` / `git status` (extract `CLI:` executable path for CLI calls).
2. Always pass absolute `cwd` when the tool accepts it, even with one visible workspace. Other windows may share the server.
3. Never claim exhaustive coverage when `[incomplete scan: ...]` is reported.
4. Load `agyrs-code-intel` / `agyrs-edit-shell` on demand for detailed schemas, options, and recovery tables.
