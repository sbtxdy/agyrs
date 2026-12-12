---
name: agyrs-edit-shell
description: Atomic edits, rename_symbol, code_actions, checkpoint, verify_delta, Windows exec, exec_batch, log_read, job_* and CLI diagnostics.
---

# agyrs-edit-shell

Always pass absolute `cwd` when the tool accepts it, even with one visible workspace. Other windows may share the server. In Codex, discover deferred tools as needed and use native `apply_patch` when required.

## `apply_edits` — Atomic edits

Use host editors for quick single-file edits without CAS/rename/symbol gates. Use `apply_edits` for `>= 2` files, renames/deletes, symbol edits, `expected_rev` CAS guards, or `syntax_check: "strict"`.

- **Modes** (flat `target`+`replacement` and `hunks[]` are mutually exclusive per file entry):
  - **Structural edits**: After an AST search, preview `{"dry_run":true,"edits":[{"path":"a.ts","expected_rev":"0123456789ab","ast":{"language":"ts","pattern":"pair($X,$X)","replacement":"single($X)"}}]}` with the actual file revision. It rewrites **all** matching nodes per file (up to 1,000), not just one page. `$X` preserves the captured source, `$$` emits `$`. Strict syntax and revisions are mandatory. No overlapping/nested hits, `best_effort`, or live LSP preview.
  - **Flat / `hunks[]`**: exact literal or `regex: true` (`$1`/`\1`), `end_target` whole-line range, `insert: "before" | "after"` whole lines, `start_line`/`end_line`, `ignore_indentation: true`.
  - **Symbol edits**: `replace_symbol` + `replacement`, `insert_symbol` + `insert: "before" | "after"` + `replacement`, or `delete_symbol` alone. Mix one with ordinary `hunks[]` per entry; repeat the path for more operations. Resolve all anchors on the same original revision; no overlaps, sequential chains or line-only edits. Use `symbol: "Type::method"` only to scope literal hunks.
  - **`patch`**: single-file diff (prefer count-free `@@` / `@@ <anchor>` / `@@ @@` headers; supports optional `ignore_indentation: true` for deterministic whitespace/indent fallback).
  - **Lifecycle ops**: `create`, `overwrite: true` (emits a non-blocking warning when shrinking large files or adding truncation placeholders), `delete: true`, `rename_to`.
- **Safety**:
  - `expected_rev`: 12-hex source revision from a slice or search; unique stale hunks auto-rebase unless `strict_rev: true`.
  - `dry_run: true` + `show_diff: true`: preview before committing `>= 3` files, renames/deletes, or structural refactors.
  - `best_effort: false` (atomic default rollback across all files); set `true` only for independent batches.
  - `syntax_check`: `"warn"` (default net-new Tree-sitter errors), `"strict"` (blocks new syntax errors), `"off"`.
  - Watch for `[api-impact: ...]` hints on exported signature changes and check affected callers.

### Effect Receipt Recovery

Check `structuredContent.write`, `syntax`, `rollback` and `tests` separately. `syntax` is not a build. `tests: "zero"` is not test coverage. For the next CAS edit, reuse `revisions[path]` or `revisions_by_index` (zero-based input edit index). Re-read omitted paths if `revisions_omitted` is nonzero. Preview and rolled-back revisions are not committed versions.

| Receipt | Meaning & Required Action |
| :--- | :--- |
| `[effects: none]` | No retained changes. Inspect `write` and `rollback` to distinguish preview, rejection and clean rollback. |
| `[effects: applied]` | Edits are on disk; **never** re-apply edits. Fix forward and re-run checks. |
| `[effects: partial]` | Partial `best_effort: true` commit; inspect per-file results and retry only failed files. |
| `[effects: unknown]` | Inspect disk / `git diff` before retrying. |
| CAS conflict | Re-read from disk first. Never patch via `sed`/`perl`/`python`. |

Never write in read-only Plan Mode. Sibling workspace roots in multi-root sessions are auto-authorized; other external writes require `--writable-dir` / `AGYRS_WRITABLE_DIRS` or `AGYRS_ALLOW_OUTSIDE_CWD=1`.

CLI: `agyrs apply --dry-run --show-diff --syntax-check strict --json-file patch.json` (or `--json-stdin`).

## `code_actions` — Semantic fixes

Preview local LSP Quick Fix / Auto-Import edits with `path` and `symbol` or `line` + `character`. Review the diff, then repeat the same selection with the exact `action_id` to apply via strict CAS. `dry_run: true` never writes. Re-preview stale actions. Never run LSP commands or apply resource operations manually.

CLI: `agyrs code-actions --path FILE --line N [--session-id ID]` — preview fixes before repeating with `--action-id HEX`.

## `rename_symbol` — Semantic rename

Query an on-demand local LSP server (`rust-analyzer`, `typescript-language-server` / `tsgo` / TS 7, `pyright` / `basedpyright`, `gopls`, or opt-in C/C++ `clangd` via `AGYRS_LSP_CPP_BIN`). Preview with `dry_run: true`. CAS-guarded workspace edits participate in session rollback and resident IPC invalidation (`agyrs rename-symbol` in CLI).

## `checkpoint` — Session rollback

- `action: "mark" | "list" | "diff" | "rollback"`: Maintains a persistent `workspace + session` rollback journal stored in `PLUGIN_DATA` outside the repo (never writes `.agyrs` inside the repo) and survives `--hot-reload`.
- `PreToolUse` (`hook-pre-tool`) captures pre-edit snapshots and AST baselines, and `PostToolUse` (`hook-post-tool`) commits external built-in editor mutations (`edit_file` / `write_file` in Antigravity, `apply_patch` in Codex) into the same session timeline (plus IPC invalidation and syntax/API notices) so `checkpoint` can diff or roll back both native and built-in edits together.
- Roll back with `target: "<tx_id>"`, `<label>`, or `"last"`, optionally scoped via `paths[]`, `dry_run: true`, or `force: true`.
- Never roll back in read-only Plan Mode. CLI: `agyrs checkpoint mark|list|diff|rollback ...`.

## `verify_delta` — Compare evidence

Compare recorded runs with the same `cwd`/`session_id` and optional `checkpoint` or `baseline` run ID. `code+verify` permits comparison only. Missing summaries, incomplete captures and `0-test` are not passing tests. CLI: `agyrs verify-delta --checkpoint LABEL`.

## Inline checks

- `verify`: single deterministic `< 15s` post-commit check (`verify_shell: "bash" | "pwsh" | "python"`, `verify_cwd`, `verify_timeout_ms`, `max_verify_chars`, `verify_foreground_wait_ms`). Use only fields in the selected edit tool's schema.
- Inline verification runs after the edit. Check `write`, `verify` and `rollback` before retrying.

## Atomic edit checks

- `format: true`: permission-gated language formatter preserving BOM/encoding/EOL before file locks. Not for structural rewrites. `syntax` describes the pre-format edit check.
- For `apply_edits`, request `rollback_on_verify_fail: true` to restore failed edits. To record a comparison baseline, use `verify_record: true` on an authorized synchronous check.

## Windows runtimes

- `bash` (Git Bash, default; `login: true`; `MSYS_NO_PATHCONV=1` default so `/flag` passes literally; use `cygpath -m`/`-w` for native args), `pwsh` (PowerShell 7), `python` (`-X utf8 -u`, `stdin` up to 1 MiB). Each invocation is a clean cold spawn. In Codex read compact shell JSON from `content`.
- Shell output, including retained logs and verification results, is not masked by agyrs. Avoid printing secrets and check host redaction before sharing output. Audit records, command previews and diagnostics are still masked.
- **Safety gate & `HOST_APPROVAL_REQUIRED`**: Follow the host's native approval flow (Codex `exec_command`; Antigravity `run_command` for confirmation and `run_command` + `manage_task` for long-lived services). Windows shell verification uses the same approval checks.
- **Child environment**: Codex sets `AGYRS_SHELL_SCRUB_ENV=1`; Antigravity defaults to `0` (opt in via `-ScrubEnv`). Use `AGYRS_SHELL_PRESERVE_ENV` for exceptions. Scrubbing filters inherited variables, not output. `ANTIGRAVITY_*` stays out of child environments regardless of the preserve list.
- CLI: `agyrs verify --timeout 120 <CMD...>` — standalone build/test compaction. Use `agyrs verify --record --session-id ID -- cargo test` to retain an authorized result.

## `exec` — Short commands

- **Compaction & digests (`exec`)**: Use `options.verify_compact` (`"always" | "on_fail" | "off"`) or `options.digest: true` for test/build/JSON/CSV summaries while retaining full output behind `log_id`. Also supports `filter_regex`, `tail_lines`, `tail_bytes`, `max_output_bytes`, `merge_stderr`, `strip_ansi`, and `encoding` (`auto`/`utf-16le`/`gb18030`).
- Replace `command` with `program` and literal `args` (use `[]` for none). Do not pass `shell`/`login` or use batch files or shell proxies. CLI: `agyrs exec --program node --arg --version` or `agyrs exec --stdin-json`. Honor `HOST_APPROVAL_REQUIRED` exactly as for `command`.

## `exec_batch` — Dependencies and parallelism

- `exec_batch` runs commands concurrently (`concurrency`, `fail_fast`) or chains dependencies via `id`, `after`, and `after_any`. Downstream steps read `$OUT_<id>` or `$FILE_<id>` (exported on `raw_file: true` or when output spills >4 KiB / >24 KiB total). In `pwsh`, use `$env:OUT_<id>` / `$env:FILE_<id>`.
- `after` requires success; `after_any` waits for termination, not captured output. Request data with `inputs: ["id"]` (complete stdout required; nonzero allowed). Omitted `inputs` infers direct legacy `OUT_`/`FILE_` references; `[]` requests no data. Use `finally: true` without `after` for cleanup after ordinary nodes despite `fail_fast`; cancellation, handoff, deadline or missing inputs can prevent cleanup.

## `log_read` — Log paging

Page retained `log_id` streams (`stream: "stdout" | "stderr" | "both"`, `offset_bytes`, `options` including `max_matches` + `tail_lines` + `filter_regex`, `verify_compact`, `digest`, `encoding`). Follow `cursor.tool` with `cursor.arguments` until `complete`, or use legacy `read_hint`. `remaining` counts readable bytes from the cursor; a running job may produce more.

## `job_start` — Background commands

Keep the `job_id` and use the original MCP connection. Antigravity opts into job tools via `-ShellTools`.

## `job_wait` — Continue a handoff

Resume a handed-off `job_id` on the same MCP connection. Never poll via `sleep`/`Start-Sleep`; explicit `timeout_ms` persists across handoff. Retry `ready.text`/`ready.port` waits from the last safe byte offset.

## `job_list` — Find active jobs

List active jobs on the same MCP connection after an interruption.

## `job_kill` — Stop jobs

Stop only the intended job IDs on the original MCP connection.

## Windows diagnostics

Use the `CLI:` executable from `SessionStart` for read-only sanitized Windows diagnostics (`--json`):

- `agyrs doctor --json` — inspect host environment, plugin/binary versions, and shell readiness (`--cwd`, `--which`, `--which-shell bash|pwsh`).
- `agyrs port-listeners <PORT> [--check-excluded] --json` — diagnose `EADDRINUSE` owning PIDs and excluded port ranges.
- `agyrs file-locks "<ABS_PATH>" --json` — diagnose `EBUSY`/`EPERM`/`EACCES` via Restart Manager.
- `agyrs audit [--last N | --failures | --id ID] [--json]` / `agyrs audit clean` — query local execution audit logs or prune expired spill files.
- `agyrs schema <TOOL> --pretty` — inspect the active schema.
