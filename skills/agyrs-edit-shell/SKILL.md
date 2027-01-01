---
name: agyrs-edit-shell
description: Atomic edits, rename_symbol, code_actions, checkpoint, verify_delta, Windows exec, exec_batch, log_read, job_* and CLI diagnostics.
---

# agyrs-edit-shell

Always pass absolute `cwd` where supported. Host editor requirements take precedence. Never mutate in Plan Mode.

## `apply_edits` — Atomic edits

- Use disjoint `target` + `replacement` or `hunks[]` on one snapshot. No chains or line-only edits. `insert`/`end_target` use whole lines. Scope with `symbol` or `symbol_edits[]`.
- JSON(C)/TOML `config_path` points to an existing value (JSON Pointer). Literal `replacement`. Batch via `hunks[]`.
- `create` + `overwrite:true` blocks placeholders shrinking 60+ lines by ≥50%. Use `hunks` for partial edits, `allow_truncation:true` only for full rewrites.
- Pass 12-hex source `rev` as `expected_rev`. `strict_rev:true` disables rebasing unique literals. Refresh stale `config_path` edits. `syntax_check:"strict"` blocks new errors. Check callers on `[api-impact: ...]`.
- Preview 3+ files, renames, deletes and structural edits via `dry_run:true`, `show_diff:true`. Group writes (`best_effort:false`).
- Replay `plan_id`, edits and options without `dry_run`. Omit `edits` if `edits_cached:true` (5 min, same server/cwd/session). Resend on miss. Re-preview on drift. `auto_mark:true` requests `first-write`. Check inventory gaps.
- AST uses path language, `expected_rev` and strict syntax. Default all hits (1,000/file). `ast.expected_matches` counts before `ast.match_id` selects one. `$X` keeps source, `$$` emits `$`. No overlaps, best effort or live LSP preview.

### Effect receipts

Check `structuredContent.effects`, `write`, `syntax` and `rollback`. Syntax skips builds. Reuse `revisions[path]` or zero-based `revisions_by_index` after commit. If `revisions_omitted`, reread missing paths.

Report disk state and diagnostics on failure. Check diff and baseline for cause.

| Receipt | Action |
| :--- | :--- |
| `[effects: none]` | Check `write`/`rollback` for preview, rejection or rollback. |
| `[effects: applied]` | Never reapply. Fix forward and retest. |
| `[effects: partial]` | Compare `applied_edit_indices` with `failed_edit_indices`. Retry only failed files. |
| `[effects: unknown]` | Check disk and `git diff` first. |
| CAS conflict | Reread from disk. Never patch via `sed`/`perl`/`python`. |

Declared sibling roots are in scope. Other external writes need approval. Never expand access on retry.

## `code_actions` — Semantic fixes

Review the LSP diff. Replay `action_id` (full or unique 8+ hex prefix) for strict CAS. `dry_run:true` only previews. Refresh stale actions. Never run server commands or resource operations.

## `rename_symbol` — Semantic rename

Writes by default (`strict_rev:true`). Pass `path`, `new_name` and `symbol` or `line` + optional UTF-16 `character`. Preview via LSP with `dry_run:true`, then replace `dry_run` with `plan_id` and resend. Supports `auto_mark`.

## `checkpoint` — Session rollback

- Mark for undo (including renames) or attribution. `PLUGIN_DATA` journals survive restarts per workspace/session.
<!-- agyrs:host=antigravity -->
- Hooks add `edit_file` / `write_file` to the session journal.
<!-- agyrs:end -->
- `last` selects the latest transaction. IDs/labels select only later ones. Review `diff`. Preview rollback via `dry_run:true`. `force:true` shows manual edits at risk. Replay `plan_rev`, target, paths and force. Refresh on drift.
- Check `mark`, inventory (last four) and baseline. On reply loss list checkpoints in-session and check disk before retry.

## `verify_delta` — Compare evidence

Match `cwd`/`session_id` and optional `checkpoint` or `baseline`. For interleaved runs pass `current_id`. `code+verify` only compares. Check coverage, zero tests, `flaky` and sanitized `error_labels`.

## Inline checks

- Prefer deterministic `verify` under 15s. Check `verify_cwd`, `verify_timeout_ms`. Bind custom checks in preview. If unbound, add only authorized allowlisted checks like `git diff --check`. `rollback_on_verify_fail:true` needs synchronous `verify`. Inspect `write`, `verify`, `rollback` before retry.

## Atomic edit checks

- Trusted Node tests use atomic `dry_run` + `preverify:{test:"t.mjs",inputs:["t.mjs"]}`. List dependencies (24 paths incl. targets). Omit `verify`. Review both runs. Commit `candidate_id` alone (5 min, same server/cwd/session).
- `format: true` needs execution access, supports AST and preserves BOM/encoding/EOL before locks. Syntax checks final bytes. `dry_run:true` + `preview_format:true` runs the project formatter and may have side effects. Drop both on `plan_id` commit and keep `format: true`.
- `tests: "zero"` means none ran. Check builds separately. `verify_record:true` saves sync results.

## Windows runtimes

- Each launch is fresh. Use `bash` (Git Bash, MSYS conversion off, `cygpath -m` for native paths), `pwsh` for objects, `python` for data.
- Batch paths via `find … -exec tool {} +` or `find … -print0 | xargs -0 -r tool`. Use `-LiteralPath` in PowerShell.
- For all Bash stages use `set -o pipefail` and end with the pipeline or chain via `&&`. Watch for SIGPIPE from `head`. In PowerShell save `$LASTEXITCODE` after native checks and `exit` with it.
- **Unmasked** output/logs/checks. Avoid secrets in commands. Redact receipts, diagnostics and logs before sharing.
- Stop on `HOST_APPROVAL_REQUIRED` for native approval, even during checks.
<!-- agyrs:host=antigravity -->
- Confirm via `run_command`. Track services via `manage_task`. Default `AGYRS_SHELL_SCRUB_ENV=0`.
<!-- agyrs:end -->
- Scrubbing filters inherited variables. `ANTIGRAVITY_*` stays out even via `AGYRS_SHELL_PRESERVE_ENV`.
- Authorized baseline via `agyrs verify --record --session-id ID -- cargo test`.

## `exec` — Short commands

- `verify_record:true` records at exit even after handoff. Check exit and `verify_record.status`. Keep `verify_record.current_id` and any `log_id`.
- Avoid piping checks. Use `options.filter_regex` + `context_lines` or `tail_lines`. `verify_compact` controls summaries. Set `verify_compact:"off"` for raw, `digest:true` for data, `encoding` for UTF-16LE/GB18030.
- No `foreground_wait_ms` in schema → 120 s cap for calls/batches. Only explicit `timeout_ms` survives handoff.
- Local `program` (.exe/.cmd/.bat, absolute or `PATH`) + literal `args` (`[]` if none). Omit `shell`/`login`. Shells/wrappers blocked by name and target. WinGet keeps `argv[0]`.
- Missing → `PROGRAM_NOT_FOUND`. Size checks may fail first. `.cmd`/`.bat` reject `"`, newlines or command lines over 8191 UTF-16 units with `SPAWN_FAILED`. No fallback. Use `stdin` for bulk data if supported. Check `locked_by` on lock errors.

## `exec_batch` — Independent parallel commands

- 1–16 commands, `concurrency` ≤8. `fail_fast` cancels running items and skips pending ones.
- Only scripts take `shell`/`login` in mixed batches.
- Check `verify_summary` and any `log_id`.
- `result_cursor` alone pages without rerunning.
- Omit dependency fields, `mutex`, `reserve_output_bytes`, `resume_id`. Pass data explicitly. No `$OUT_*`/`$FILE_*` injection.

## `log_read` — Log paging

- Auto build summaries require this tool and no filters or tails.
- Reuse one ID + `failure_context:true` for errors, drift and rerun hints.
- Search via `options.filter_regex`, `max_matches`, optional `context_lines`. Omit tails initially. Decode with `options.encoding`.
- Follow `read_hint` or `cursor.tool` + `cursor.arguments`. Capture loss can leave `complete:false` without a cursor. `remaining` counts readable bytes. For `omitted` use `offset_bytes`/`stderr_offset_bytes`.

## `job_start` — Background commands

Run services directly without `&` or detached launchers. Keep `job_id` on this connection. After a lost response check for a running job before retrying.

## `job_wait` — Continue a handoff

Use `job_ids` + `mode:"any"`/`"all"`. Check `condition_met` and exits. `by_input_order:true` aligns `jobs` and optional `statuses` by input index. One `job_id` for output/readiness. With `wait_for_output`, omitted offsets start at each stream's end. Pass offsets to read earlier output. `wait_ms` limits waiting only. Never poll via sleep. `status_known:false` means unknown.

## `job_list` — Find jobs

Includes finished jobs by default. Use `status:"running"` for active jobs on this connection. Page with `result_cursor` alone.

## `job_kill` — Stop jobs

Stop intended IDs on this connection only. Cancellation is checked after validation. Once dispatched, the stop continues despite request cancellation. Check the stop receipt. If available, confirm via the wait or list tool.

## Windows diagnostics

Read-only (`--json`) via `agyrs doctor`, `agyrs port-listeners <PORT>` or `agyrs port-listeners --all --process node`. For files or dirs use `agyrs file-locks "<ABS_PATH>"` (`--max-depth` 0–8, default 1).
