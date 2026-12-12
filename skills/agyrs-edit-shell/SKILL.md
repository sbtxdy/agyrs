---
name: agyrs-edit-shell
description: Atomic edits, rename_symbol, code_actions, checkpoint, changes, verify_delta, Windows exec, exec_batch, log_read, job_* and CLI diagnostics.
---

# agyrs-edit-shell

Atomic multi-file refactoring, unified rollback checkpoints, Windows native shell execution (`exec`, `exec_batch`, `log_read`), and host diagnostics via `mcpServers.agyrs` or the `CLI:` binary from `SessionStart`.

In Codex, pass absolute `cwd`, discover deferred tools, and use native `apply_patch` when required. The local plugin enables all four job tools and environment scrubbing. Read compact shell JSON from `content` and resume jobs on the same MCP connection.

## 1. Atomic Edits (`apply_edits`)

Use built-in `edit_file` / `write_file` for quick single-file edits without CAS/rename/symbol/verify gates. Use `apply_edits` for `>= 2` files, renames/deletes, symbol edits, `expected_rev` CAS guards, `syntax_check: "strict"`, or `< 15s` inline `verify`.

- **Modes** (flat `target`+`replacement` and `hunks[]` are mutually exclusive per file entry):
  - **Structural edits**: After `batch_search` type `ast`, preview `{"dry_run":true,"edits":[{"path":"a.ts","expected_rev":"0123456789ab","ast":{"language":"ts","pattern":"pair($X,$X)","replacement":"single($X)"}}]}` with the actual file revision. It rewrites **all** matching nodes per file (up to 1,000), not just one page. `$X` preserves the captured source, `$$` emits `$`. Strict syntax and revisions are mandatory. No overlapping/nested hits, `format`, `best_effort`, or live LSP preview.
  - **Flat / `hunks[]`**: exact literal or `regex: true` (`$1`/`\1`), `end_target` whole-line range, `insert: "before" | "after"` whole lines, `start_line`/`end_line`, `ignore_indentation: true`.
  - **Symbol edits**: `replace_symbol` + `replacement`, `insert_symbol` + `insert: "before" | "after"` + `replacement`, or `delete_symbol` alone. Mix one with ordinary `hunks[]` per entry; repeat the path for more operations. Resolve all anchors on the same original revision; no overlaps, sequential chains or line-only edits. Use `symbol: "Type::method"` only to scope literal hunks.
  - **`patch`**: single-file diff (prefer count-free `@@` / `@@ <anchor>` / `@@ @@` headers; supports optional `ignore_indentation: true` for deterministic whitespace/indent fallback).
  - **Lifecycle ops**: `create`, `overwrite: true` (emits a non-blocking warning when shrinking large files or adding truncation placeholders), `delete: true`, `rename_to`.
- **Safety & formatting**:
  - `expected_rev`: 12-hex rev from `read_slices`/`batch_search`; unique stale hunks auto-rebase unless `strict_rev: true`.
  - `dry_run: true` + `show_diff: true`: preview before committing `>= 3` files, renames/deletes, or structural refactors.
  - `best_effort: false` (atomic default rollback across all files); set `true` only for independent batches.
  - `format: true`: permission-gated language formatter preserving BOM/encoding/EOL before file locks (omit in `-SkipShell` / code-only profile).
  - `syntax_check`: `"warn"` (default net-new Tree-sitter errors), `"strict"` (blocks new syntax errors), `"off"`.
  - `verify`: single deterministic `< 15s` post-commit check (`verify_shell: "bash" | "pwsh" | "python"`, `verify_cwd`, `verify_timeout_ms`, `max_verify_chars`, `rollback_on_verify_fail: true`, `verify_foreground_wait_ms`; omit all `verify*` params in code-only profile).
  - Watch for `[api-impact: ...]` hints on exported signature changes and follow up with `analyze(action: "diff_impact")`.

### Effect Receipt Recovery

Check `structuredContent.write`, `syntax`, `verify`, `rollback` and `tests` separately. `syntax` describes the pre-format edit check; it is not a build. `tests: "zero"` is not test coverage. For the next CAS edit, reuse `revisions[path]` or `revisions_by_index` (zero-based input edit index). Re-read omitted paths if `revisions_omitted` is nonzero. Preview and rolled-back revisions are not committed versions.

| Receipt | Meaning & Required Action |
| :--- | :--- |
| `[effects: none]` | No retained changes. Inspect `write` and `rollback` to distinguish preview, rejection and clean rollback. |
| `[effects: applied]` | Edits are on disk (e.g. `Verify [FAIL]`); **never** re-apply edits—fix forward and re-run verification. |
| `[effects: partial]` | Partial `best_effort: true` commit; inspect per-file results and retry only failed files. |
| `[effects: unknown]` | Inspect disk / `git diff` / `checkpoint` before retrying. |
| CAS conflict | Re-read from disk with `read_slices` first. Never patch via `sed`/`perl`/`python`. |

## 2. Semantic fixes, rename and checkpoints

- **`code_actions`**: Preview local LSP Quick Fix / Auto-Import edits with `path` and `symbol` or `line` + `character`. Review the diff, then repeat the same selection with the exact `action_id` to apply via strict CAS and `checkpoint`. `dry_run: true` never writes. Re-preview stale actions. Never run LSP commands or apply resource operations manually.

- **`rename_symbol`**: Queries an on-demand local LSP server (`rust-analyzer`, `typescript-language-server` / `tsgo` / TS 7, `pyright` / `basedpyright`, `gopls`, or opt-in C/C++ `clangd` via `AGYRS_LSP_CPP_BIN`), maps its workspace edits into CAS-guarded `apply_edits` hunks (including `dry_run: true` preview and optional post-commit `verify` in unified mode), and participates in `checkpoint` rollback and resident IPC invalidation (`agyrs rename-symbol` in CLI).
- **`checkpoint`** (`action: "mark" | "list" | "diff" | "rollback"`): Maintains a persistent `workspace + session` rollback journal stored in `PLUGIN_DATA` outside the repo (never writes `.agyrs` inside the repo) and survives `--hot-reload`.

- `PreToolUse` (`hook-pre-tool`) captures pre-edit snapshots and AST baselines, and `PostToolUse` (`hook-post-tool`) commits external built-in `edit_file` / `write_file` mutations into the same session timeline (plus IPC invalidation and syntax/API notices) so `checkpoint` can diff or roll back both `apply_edits` and built-in edits together.
- Roll back with `target: "<tx_id>"`, `<label>`, or `"last"`, optionally scoped via `paths[]`, `dry_run: true`, or `force: true`.
- **Workspace boundaries**: sibling workspace roots in multi-root sessions are auto-authorized; other external writes require `--writable-dir` / `AGYRS_WRITABLE_DIRS` or `AGYRS_ALLOW_OUTSIDE_CWD=1`. Never call `apply_edits` or `checkpoint(action: "rollback")` in read-only Plan Mode.

## 3. Windows Native Shell (`exec`, `exec_batch`, `log_read`, `job_*`)

- **Runtimes**: `bash` (Git Bash, default; `login: true`; `MSYS_NO_PATHCONV=1` default so `/flag` passes literally; use `cygpath -m`/`-w` for native args), `pwsh` (PowerShell 7), `python` (`-X utf8 -u`, `stdin` up to 1 MiB). Each invocation is a clean cold spawn; pass `cwd` for multi-root or external dirs.
- **Compaction & digests (`exec`)**: Use `options.verify_compact` (`"always" | "on_fail" | "off"`) or `options.digest: true` for test/build/JSON/CSV summaries while retaining full output behind `log_id`. Also supports `filter_regex`, `tail_lines`, `tail_bytes`, `max_output_bytes`, `merge_stderr`, `strip_ansi`, and `encoding` (`auto`/`utf-16le`/`gb18030`).
- Treat `[REDACTED]` as a display placeholder. For ordinary source code, confirm the original line and `rev` with `read_slices` before choosing edit anchors. Keep output redaction enabled.
- `exec_batch` runs commands concurrently (`concurrency`, `fail_fast`) or chains dependencies via `id`, `after`, and `after_any`. Downstream steps read `$OUT_<id>` or `$FILE_<id>` (exported on `raw_file: true` or when output spills >4 KiB / >24 KiB total). In `pwsh`, use `$env:OUT_<id>` / `$env:FILE_<id>`.
- `after` requires success; `after_any` waits for termination, not captured output. Request data with `inputs: ["id"]` (complete stdout required; nonzero allowed). Omitted `inputs` infers direct legacy `OUT_`/`FILE_` references; `[]` requests no data. Use `finally: true` without `after` for cleanup after ordinary nodes despite `fail_fast`; cancellation, handoff, deadline or missing inputs can prevent cleanup.
- In `exec`, replace `command` with `program` and literal `args` (use `[]` for none). Do not pass `shell`/`login` or use batch files or shell proxies. CLI: `agyrs exec --program node --arg --version`. Honor `HOST_APPROVAL_REQUIRED` exactly as for `command`.
- To compare results, explicitly use `agyrs verify --record --session-id ID -- cargo test` or `verify_record: true` on an authorized synchronous inline verify. Call lazy `verify_delta` with the same `cwd`/`session_id` and optional `checkpoint` or `baseline` run ID. It only compares; `code+verify` does not grant execution. Missing summaries, incomplete captures and `0-test` are not passing tests.
- **Log paging (`log_read`)**: Page retained `log_id` streams (`stream: "stdout" | "stderr" | "both"`, `offset_bytes`, `options` including `max_matches` + `tail_lines` + `filter_regex`, `verify_compact`, `digest`, `encoding`). Follow `cursor.tool` with `cursor.arguments` until `complete`, or use legacy `read_hint`. `remaining` counts readable bytes from the cursor; a running job may produce more.
- **Safety gate & `HOST_APPROVAL_REQUIRED`**: Follow the host's native approval flow. In Antigravity use `run_command` for confirmation and `run_command` + `manage_task` for long-lived services.
- Windows shell verification uses the same approval checks and output redaction settings as `exec`. Inline verification runs after the edit: check `write` and `rollback` before retrying. `ANTIGRAVITY_*` stays out of child environments regardless of the preserve list.
- **Output redaction & env**: `AGYRS_SHELL_REDACT_OUTPUT=1` is enabled by default to redact credentials/secrets in command output; `AGYRS_SHELL_SCRUB_ENV=0` by default (set `"1"` with `AGYRS_SHELL_PRESERVE_ENV` when scrubbed child env is required).
- **`job_*`**: Antigravity opts into `job_start`, `job_wait`, `job_list`, and `job_kill` via `-ShellTools`. When present, continue handed-off `job_id`s with `job_wait` (never poll via `sleep`/`Start-Sleep`; explicit `timeout_ms` persists across handoff; retry `ready.text`/`ready.port` waits from the last safe byte offset).

## 4. Windows Diagnostics & CLI Fallbacks

Use the `CLI:` executable from `SessionStart` for read-only sanitized Windows diagnostics (`--json`) and shell fallbacks:

- `agyrs doctor --json` — inspect host environment, plugin/binary versions, and shell readiness (`--cwd`, `--which`, `--which-shell bash|pwsh`).
- `agyrs port-listeners <PORT> [--check-excluded] --json` — diagnose `EADDRINUSE` owning PIDs and excluded port ranges.
- `agyrs file-locks "<ABS_PATH>" --json` — diagnose `EBUSY`/`EPERM`/`EACCES` via Restart Manager.
- `agyrs audit [--last N | --failures | --id ID] [--json]` / `agyrs audit clean` — query local execution audit logs or prune expired spill files.
- `agyrs apply --dry-run --show-diff --syntax-check strict --json-file patch.json` (or `--json-stdin`).
- `agyrs checkpoint mark|list|diff|rollback ...` — inspect or revert session checkpoints from CLI.
- `agyrs code-actions --path FILE --line N [--session-id ID]` — preview fixes before repeating with `--action-id HEX`.
- `agyrs changes --target LABEL` and `agyrs verify-delta --checkpoint LABEL` — check `verify` for the result and `complete` for evidence coverage.
- `agyrs verify --timeout 120 <CMD...>` — standalone build/test compaction outside MCP.
- `agyrs exec --stdin-json` / `agyrs schema <TOOL> --pretty` — inspect or run shell jobs directly.
