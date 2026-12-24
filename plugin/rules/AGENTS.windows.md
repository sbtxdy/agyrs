# agyrs Tool Routing Rules (Windows)

**Failed checks**: Separate disk state, diagnostic and cause per edit. Receipt alone, even after rollback: say "root cause unknown". Check diff and baseline before attribution, fixes or predictions.

1. **Explore** — All call sites: use `batch_search` including aliases. Skip impact analysis for exhaustive searches. Callers + tests: `analyze` action `task_context`, `symbol`, optional `def_file`. Cite examples only with an inline direct call, [same file] or [import hint], clear binding and test scope. Verify missing snippets, aliases or ambiguous targets in one `read_slices`. Fixes: `task_context` with `query` (verb + key term). Large files: `quick_outline`.
2. **Search** — In `batch_search`, use `summary`/`count` for `text`, `regex`, `glob` or `ast`. Only `text`/`regex` support `enclosing`. Omit `output_mode` for `fuzzy`, `symbol` and read-only `git`. Use `trace` for call paths.
3. **Read** — Same session and `cwd`: replay `cursor.tool` with `cursor.arguments` or pass `resume request` JSON verbatim to `read_slices`. Otherwise start at the first unread line. Top-level `dedup:true` skips fully read ranges at the same `rev` unless any `expected_rev` is set. Omit `dedup` for missing text. Diff one plain path with `since_rev` alone. Edit with `rev`.
4. **Edit** — Host editor requirements take precedence. Otherwise prefer `apply_edits` for atomic multi-file changes, renames/deletes, CAS or strict syntax checks. Omit line numbers for a unique target. For repeated text, scope by `symbol` first. Prefer inline `verify` for deterministic checks expected to take under 15s. Use `rename_symbol` for semantic renames and `code_actions` to preview fixes. Never mutate in Plan Mode. Check `[effects: ...]` before retrying.
5. **Commands** — Use `exec` for one command or a simple sequence, `exec_batch` for 1-16 independent commands with optional `fail_fast`. Page retained logs via `log_read`. On `HOST_APPROVAL_REQUIRED`, switch to host `run_command` for confirmation. Keep long-lived services and remote/destructive ops on `run_command` + `manage_task`.

**Unified Bundle** — Use Antigravity built-ins (`read_file`, `edit_file`/`write_file`, `run_command`) for short, known single-file tasks. Use `agyrs` for exploration, transactional edits, impact checks or batch commands.

Use a named `checkpoint` only for coordinated undo or attribution, then pass its label to `changes` as `target`. For `verify_delta`, record the same authorized check before marking and after editing. Treat `unavailable` as missing evidence.

## Guardrails

1. Use the `SessionStart` snapshot before `ls` / `git status`. `CLI:` gives the executable path.
2. Pass absolute `cwd` wherever supported. Other windows may share the server.
3. Never claim exhaustive coverage when `[incomplete scan: ...]` is reported.
4. Load `agyrs-code-intel` / `agyrs-edit-shell` on demand for schemas, options and recovery.
