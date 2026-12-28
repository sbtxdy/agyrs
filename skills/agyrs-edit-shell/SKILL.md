---
name: agyrs-edit-shell
description: Atomic edits, rename_symbol, code_actions, checkpoint, verify_delta, Windows exec, exec_batch, log_read, job_* and CLI diagnostics.
---

# agyrs-edit-shell

Always pass absolute `cwd` where supported. Host editor requirements take precedence. Never mutate in Plan Mode.
<!-- agyrs:host=codex -->
In Codex, find tools by `agyrs` + name. When native `apply_patch` is required, group edits in one call and skip `apply_edits` even for previews. If the checkpoint receipt is missing, confirm via `read_slices` and report rollback evidence.
<!-- agyrs:end -->

## `apply_edits` — Atomic edits

- Anchor disjoint `target` + `replacement` or `hunks[]` on one snapshot. No chaining or line-only edits. `insert` and `end_target` use whole lines. Scope literals with `symbol` or group in `symbol_edits[]`.
- For JSON, JSONC or TOML use `config_path` (JSON Pointer to an existing value) and a literal `replacement`. Group keys in `hunks[]`.
- `create` with `overwrite:true` blocks truncation placeholders if a file of 60+ lines loses at least half. Use `hunks` for partial edits. Reserve `allow_truncation:true` for intentional overwrites.
- Pass the 12-hex source `rev` as `expected_rev`. Unique stale hunks can rebase unless `strict_rev:true`. `syntax_check:"strict"` blocks new errors. Check callers on `[api-impact: ...]`.
- Preview 3+ files, renames, deletes and structural edits with `dry_run:true`, `show_diff:true`. Keep related writes atomic (`best_effort:false`).
- Replay `plan_id`, edits and options without `dry_run`. `edits_cached:true` permits omitting `edits` for 5 min on the same server, workspace and session. Resend on miss. Re-preview on drift. `auto_mark:true` requests `first-write`. Check inventory gaps.
- AST infers language from path. Require `expected_rev` and strict syntax. Default all hits (1,000/file). `ast.expected_matches` checks totals before `ast.match_id` selects one. `$X` keeps source, `$$` emits `$`. No overlaps, best effort or live LSP preview.

### Effect Receipt Recovery

Check `structuredContent.write`, `syntax` and `rollback`. Syntax skips builds. Reuse committed `revisions[path]` or zero-based `revisions_by_index`. Reread `revisions_omitted` paths.

Report disk state and diagnostics on failure. Check diff and baseline for cause.

| Receipt | Meaning & Required Action |
| :--- | :--- |
| `[effects: none]` | Check `write` and `rollback` for preview, rejection or clean rollback. |
| `[effects: applied]` | **Never** reapply. Fix forward and rerun checks. |
| `[effects: partial]` | Inspect `best_effort` results. Retry only failed files. |
| `[effects: unknown]` | Inspect disk / `git diff` before retrying. |
| CAS conflict | Re-read from disk first. Never patch via `sed`/`perl`/`python`. |

Declared sibling roots are in scope. Other external writes need explicit authorization. Never broaden permissions to retry.

## `code_actions` — Semantic fixes

Review the LSP diff. Repeat selection with `action_id` (full or unique 8+ hex prefix) for strict CAS. `dry_run:true` previews only. Refresh stale actions. Never run server commands or resource operations.

## `rename_symbol` — Semantic rename

Preview via local LSP with `dry_run:true`. Replay with `plan_id` for strict CAS (default `strict_rev:true`). Supports `auto_mark`, rollback and index invalidation.

## `checkpoint` — Session rollback

- Mark before coordinated undo or attribution. `PLUGIN_DATA` journals survive process restarts per workspace and session.
<!-- agyrs:host=antigravity -->
- Hooks add `edit_file` / `write_file` to the session journal.
<!-- agyrs:end -->
<!-- agyrs:host=codex -->
- Managed hooks record one transaction per `apply_patch` call and workspace. Check each root for missing snapshots.
<!-- agyrs:end -->
- `last` selects the latest transaction. An ID or label selects only later transactions. Review `diff`. Preview rollback with `dry_run:true`. `force:true` shows manual edits at risk. Replay `plan_rev`, target, paths and force setting. Refresh on drift.
- Check `mark` anchor, inventory (last four) and baseline. `changes` lists totals first. Replay `cursor.arguments` in-session. Restart on drift.

## `verify_delta` — Compare evidence

Match `cwd`/`session_id` and optional `checkpoint` or `baseline`. Use `current_id` for interleaved runs. `code+verify` only compares. Check summary, coverage, zero tests, `flaky` and sanitized `error_labels`.

## Inline checks

- Prefer deterministic `verify` under 15s. Check `verify_cwd` and `verify_timeout_ms`. Bind custom checks in preview. Only add an authorized allowlisted check like `git diff --check` if none was bound. `rollback_on_verify_fail:true` needs synchronous checks. Before retrying check `write`, `verify`, `rollback`.

## Atomic edit checks

- `format: true` supports AST rewrites, needs execution permission and preserves BOM/encoding/EOL before locks. Syntax checks cover final bytes. Add `dry_run:true` and `preview_format:true` for preview. Drop both on `plan_id` commit.
- `tests: "zero"` means no tests ran. Check builds separately. `verify_record:true` saves synchronous results.

## Windows runtimes

- Each launch is fresh. Use `bash` (Git Bash, MSYS conversion off, `cygpath -m` for native paths), `pwsh` for objects, `python` for data.
- Batch independent paths via `find … -exec tool {} +` or `find … -print0 | xargs -0 -r tool`. Use `-LiteralPath` in PowerShell.
- When all Bash stages must pass, use `set -o pipefail` and end with the pipeline or chain via `&&`. `head` can cause SIGPIPE. In PowerShell save `$LASTEXITCODE` right after a native check and `exit` with it.
- **Unmasked** output/logs/checks. Avoid secrets and redact before sharing. Audits, command previews and diagnostics stay masked.
- Stop on `HOST_APPROVAL_REQUIRED` for native approval, even during checks.
<!-- agyrs:host=codex -->
- Use `exec_command` for approval. Read JSON from `content`. Default `AGYRS_SHELL_SCRUB_ENV=1`.
<!-- agyrs:end -->
<!-- agyrs:host=antigravity -->
- Confirm via `run_command`. Track services via `manage_task`. Default `AGYRS_SHELL_SCRUB_ENV=0`.
<!-- agyrs:end -->
- Scrubbing filters inherited variables. `ANTIGRAVITY_*` stays out even via `AGYRS_SHELL_PRESERVE_ENV`.
- Authorized baseline via `agyrs verify --record --session-id ID -- cargo test`.

## `exec` — Short commands

- `verify_record:true` records on exit even after handoff. Check exit and `verify_record.status`. Keep `verify_record.current_id` and `log_id`.
- Avoid piping checks. In `options` use `filter_regex` + `context_lines` or `tail_lines`. Long builds auto-summarize. Use `verify_compact:"off"` for raw, `digest:true` for data, `encoding` for UTF-16LE/GB18030.
- No `foreground_wait_ms` in schema → 120 s cap for calls/batches. Only explicit `timeout_ms` survives handoff.
- Local `program` (.exe/.cmd/.bat, absolute or `PATH`) + literal `args` (`[]` if none). Omit `shell`/`login`. Shells/wrappers blocked by name and target. WinGet keeps `argv[0]`.
- Missing → `PROGRAM_NOT_FOUND`. `.cmd`/`.bat` reject `"`, newlines or >8191 UTF-16 units total with `SPAWN_FAILED`. No fallback. Use `stdin` for bulk data if supported. Check `locked_by` on lock errors.

## `exec_batch` — Independent parallel commands

<!-- agyrs:host=codex -->
Search for `agyrs exec_batch`.
<!-- agyrs:end -->
- 1–16 independent commands, `concurrency` up to 8. `fail_fast` cancels running items and skips pending ones.
- In mixed batches set `shell`/`login` only on script items.
- Check `verify_summary` and each `log_id`.
- `result_cursor` alone pages without rerunning.
- Omit dependency fields, `mutex`, `reserve_output_bytes`, `resume_id`. Pass data explicitly. No `$OUT_*`/`$FILE_*` injection.

## `log_read` — Log paging

- Reuse one ID + `failure_context:true` for errors, drift and rerun hints.
- Search retained logs via `options.filter_regex`, `max_matches`, optional `context_lines`. Omit tails initially. Decode via `options.encoding`.
- Follow `read_hint` or `cursor.tool` + `cursor.arguments`. Capture loss can leave `complete:false` without a cursor. `remaining` counts readable bytes. For `omitted` use `offset_bytes`/`stderr_offset_bytes`.

## `job_start` — Background commands

Run services directly without `&` or detached launchers. Keep `job_id` on this connection.

## `job_wait` — Continue a handoff

<!-- agyrs:host=codex -->
Search for `agyrs job_wait`.
<!-- agyrs:end -->

Use `job_ids` + `mode:"any"`/`"all"`. Check `condition_met` and exits. `by_input_order:true` aligns `jobs` and optional `statuses` by input index. One `job_id` for output/readiness. Resume at last safe offset. `wait_ms` limits waiting only. Never poll via sleep. `status_known:false` means unknown.

## `job_list` — Find active jobs

Recover on this connection. Page with `result_cursor` alone.

## `job_kill` — Stop jobs

Stop intended IDs on this connection only. Cancellation is checked after validation. Once dispatched, the stop continues despite request cancellation. Confirm via `job_wait` or `job_list`.

## Windows diagnostics

Read-only (`--json`) via `agyrs doctor`, `agyrs port-listeners <PORT>` or `agyrs port-listeners --all --process node`. For files or dirs use `agyrs file-locks "<ABS_PATH>"` (`--max-depth` 0–8, default 1).
