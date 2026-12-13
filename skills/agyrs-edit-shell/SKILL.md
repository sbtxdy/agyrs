---
name: agyrs-edit-shell
description: Atomic edits, rename_symbol, code_actions, checkpoint, verify_delta, Windows exec, exec_batch, log_read, job_* and CLI diagnostics.
---

# agyrs-edit-shell

Always pass absolute `cwd` when the tool accepts it. Host editor requirements take precedence, even for multi-file edits. Never mutate in Plan Mode.
<!-- agyrs:host=codex -->
In Codex, discover deferred tools as needed. When the host or task requires native `apply_patch`, do not call agyrs `apply_edits`, including for atomic multi-file edits or previews. Use one `apply_patch` call for a coordinated change. If a checkpoint is unavailable, confirm final values with `read_slices` and report available rollback evidence.
<!-- agyrs:end -->

## `apply_edits` — Atomic edits

Skip this section when the host mandates its editor. Otherwise `apply_edits` supports atomic batches, renames/deletes, symbol edits, CAS and strict syntax checks.

- Resolve all anchors on the original snapshot. No overlaps, sequential chains or line-only edits. Choose flat `target` + `replacement` or `hunks[]`, never both. `insert` and `end_target` operate on whole lines. Mix at most one symbol operation per entry with ordinary hunks; repeat the path for more. `symbol` only scopes literal hunks.
- Use the 12-hex source `rev` as `expected_rev`. Unique stale hunks can rebase unless `strict_rev:true`. `syntax_check:"strict"` blocks new syntax errors; the default warns. Inspect affected callers on `[api-impact: ...]`.
- Preview with `dry_run:true` and `show_diff:true` before changing 3+ files, renaming, deleting or refactoring structurally. Keep atomic rollback (`best_effort:false`) unless changes are independent.
- AST rewrites affect **all** matching nodes per file (up to 1,000), not just one search page. `$X` preserves captured source; `$$` emits `$`. Require strict syntax and revisions. No nested/overlapping hits, best effort or live LSP preview.

### Effect Receipt Recovery

Check `structuredContent.write`, `syntax` and `rollback` separately. `syntax` is not a build. For the next CAS edit, reuse `revisions[path]` or `revisions_by_index` (zero-based input edit index). Re-read omitted paths if `revisions_omitted` is nonzero. Preview and rolled-back revisions are not committed versions.

For each failed check, report disk state and diagnostic. With receipts alone, state that the cause is unknown, even after rollback. Check the diff and baseline before blaming the patch.

| Receipt | Meaning & Required Action |
| :--- | :--- |
| `[effects: none]` | No retained changes. Inspect `write` and `rollback` to distinguish preview, rejection and clean rollback. |
| `[effects: applied]` | Edits are on disk; **never** re-apply edits. Fix forward and re-run checks. |
| `[effects: partial]` | Partial `best_effort: true` commit; inspect per-file results and retry only failed files. |
| `[effects: unknown]` | Inspect disk / `git diff` before retrying. |
| CAS conflict | Re-read from disk first. Never patch via `sed`/`perl`/`python`. |

Declared sibling workspace roots are in scope. Other external writes require explicit authorization; do not broaden permissions to retry.

## `code_actions` — Semantic fixes

Preview LSP text edits and review the diff. Repeat the same selection with the exact `action_id` to apply via strict CAS. `dry_run:true` never writes. Re-preview stale actions. Never run LSP commands or apply resource operations manually.

## `rename_symbol` — Semantic rename

Preview cross-file renames with `dry_run:true`. A local LSP is required; do not substitute a blind text replacement. CAS-guarded edits participate in session rollback and index invalidation.

## `checkpoint` — Session rollback

- Mark before edits needing coordinated undo or attribution, not every small change. The journal is scoped to workspace + session, stored outside the repo in `PLUGIN_DATA`, and survives `--hot-reload`.
<!-- agyrs:host=antigravity -->
- With the plugin hooks enabled, `edit_file` / `write_file` changes join the same session timeline.
<!-- agyrs:end -->
<!-- agyrs:host=codex -->
- With managed plugin hooks enabled, `apply_patch` records one transaction per workspace and call. Check each root and any missing snapshot notices.
<!-- agyrs:end -->
- Inspect `diff` and preview rollback with `dry_run:true`. Return the preview's `plan_rev` with the same target, paths and force option. Re-preview after stale evidence. `force` can overwrite manual changes.
- `mark` reports the rollback anchor, file inventory and verification baseline separately. Only four inventories are retained. `changes` gives totals first. Follow `cursor.arguments` in the same session for details and restart if the evidence changes.

## `verify_delta` — Compare evidence

Compare recorded runs with the same `cwd`/`session_id` and optional `checkpoint` or `baseline`. `code+verify` permits comparison only. Missing summaries, incomplete captures and zero tests are not passes.

## Inline checks

- Prefer inline `verify` for one deterministic check expected to take under 15s. This is a recommendation, not a timeout. See the selected tool's schema for `verify_cwd`, `verify_timeout_ms` defaults and supported options.
- Checks run after the edit. Inspect `write`, `verify` and `rollback` before retrying.

## Atomic edit checks

- Check `tests` separately: `tests: "zero"` is not test coverage.
- `format: true` runs a permission-gated formatter before file locks and preserves BOM/encoding/EOL. Changed bytes get a final syntax check when enabled. Structural rewrites exclude formatting.
- For `apply_edits`, request `rollback_on_verify_fail: true` to restore failed edits. To record a comparison baseline, use `verify_record: true` on an authorized synchronous check.

## Windows runtimes

- Use `bash` by default (Git Bash; MSYS path conversion off, use `cygpath -m` for native args), `pwsh` for PowerShell objects, `python` for data processing. Each invocation starts fresh.
- Shell output, retained logs and check results are **not masked**. Avoid printing secrets and check redaction before sharing. Audit records, command previews and diagnostics remain masked.
- On `HOST_APPROVAL_REQUIRED`, stop and follow native host approval. The same gate applies to verification.
<!-- agyrs:host=codex -->
- Use `exec_command` for native approval. Read compact shell JSON from `content`. Default: `AGYRS_SHELL_SCRUB_ENV=1`.
<!-- agyrs:end -->
<!-- agyrs:host=antigravity -->
- Use `run_command` for confirmation, plus `manage_task` for long-lived services. Default: `AGYRS_SHELL_SCRUB_ENV=0`.
<!-- agyrs:end -->
- Scrubbing filters inherited variables, not output. `ANTIGRAVITY_*` stays out of children even with `AGYRS_SHELL_PRESERVE_ENV`.
- To retain an authorized baseline: `agyrs verify --record --session-id ID -- cargo test`.

## `exec` — Short commands

- Use `options.verify_compact` for builds/tests or `options.digest:true` for structured data. Keep any returned `log_id` for the full output. Set `options.encoding` for UTF-16LE or GB18030 if needed.
- Follow the active schema. When it omits `foreground_wait_ms`, execution is synchronous with a 120,000 ms ceiling, including the shared batch deadline.
- For direct executables replace `command` with `program` and literal `args` (`[]` for none). No `shell`/`login`, batch files or shell proxies. The same approval gate applies.

## `exec_batch` — Dependencies and parallelism

- Use `exec_batch` for 1-16 parallel or DAG commands. Read `$OUT_<id>` or `$FILE_<id>` (on `raw_file:true` or spill above 4 KiB / 24 KiB total). In `pwsh`, use `$env:OUT_<id>` / `$env:FILE_<id>`.
- `after` requires success; `after_any` waits for termination, not captured output. Request data with `inputs: ["id"]` (complete stdout required; nonzero allowed). Omitted `inputs` infers direct legacy `OUT_`/`FILE_` references; `[]` requests no data. Use `finally: true` without `after` for cleanup after ordinary nodes despite `fail_fast`; cancellation, handoff, deadline or missing inputs can prevent cleanup.

## `log_read` — Log paging

Page a retained `log_id` rather than rerunning a command. Replay `cursor.tool` with `cursor.arguments` until `complete`, or use legacy `read_hint`. `remaining` counts readable bytes from the cursor; a running job may produce more.

## `job_start` — Background commands

Keep the `job_id` and use the original MCP connection.

## `job_wait` — Continue a handoff

Resume a handed-off `job_id` on the same MCP connection. Never poll via `sleep`/`Start-Sleep`. Explicit `timeout_ms` persists across handoff. Retry `ready.text`/`ready.port` waits from the last safe byte offset. `JOB_NOT_FOUND` with `status_known:false` leaves the job outcome unknown even when `still_running:false` is present.

## `job_list` — Find active jobs

List active jobs on the same MCP connection after an interruption.

## `job_kill` — Stop jobs

Stop only the intended job IDs on the original MCP connection.

## Windows diagnostics

Use the `CLI:` executable from `SessionStart`: `agyrs doctor --json` for readiness, `agyrs port-listeners <PORT> --json` for `EADDRINUSE`, `agyrs file-locks "<ABS_PATH>" --json` for file contention. These diagnostics are read-only and sanitized. Check options with `agyrs schema <TOOL> --pretty`.
