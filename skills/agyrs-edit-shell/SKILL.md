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

- Mark before coordinated undo or attribution. `PLUGIN_DATA` journals survive `--hot-reload` per workspace and session.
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

- Each launch is fresh. Prefer `bash` (Git Bash, MSYS conversion off, `cygpath -m` for native args), `pwsh` for objects, `python` for data.
- Output, logs and checks are **unmasked**. Avoid secrets. Redact before sharing. Audits, command previews and diagnostics stay masked.
- On `HOST_APPROVAL_REQUIRED` stop for native approval, including during verification.
<!-- agyrs:host=codex -->
- Use `exec_command` for native approval. Read compact shell JSON from `content`. Default: `AGYRS_SHELL_SCRUB_ENV=1`.
<!-- agyrs:end -->
<!-- agyrs:host=antigravity -->
- Use `run_command` for confirmation, plus `manage_task` for long-lived services. Default: `AGYRS_SHELL_SCRUB_ENV=0`.
<!-- agyrs:end -->
- Scrubbing filters inherited variables. `ANTIGRAVITY_*` stays out even via `AGYRS_SHELL_PRESERVE_ENV`.
- Record a baseline with authorized `agyrs verify --record --session-id ID -- cargo test`.

## `exec` — Short commands

- `verify_record:true` records on exit, even after handoff. Save `verify_record.current_id` and `log_id`. Long replayable builds auto-summarize. Use `options.verify_compact:"off"` for raw previews, `options.digest:true` for data, `options.encoding` for UTF-16LE or GB18030.
- Without `foreground_wait_ms` in schema, calls and batches cap at 120,000 ms.
- For local `.exe`, `.cmd`, `.bat` use `program` (absolute or `PATH`) and literal `args` (`[]` for none). Omit `shell` and `login`. Interpreters and wrappers are blocked by name and target. WinGet links retain `argv[0]`.
- Missing program → `PROGRAM_NOT_FOUND`. Batch args with `"` or newlines → `SPAWN_FAILED`, no fallback. Check exit, output and `locked_by` on lock errors.

## `exec_batch` — Dependencies and parallelism

<!-- agyrs:host=codex -->
Search for `agyrs exec_batch`.
<!-- agyrs:end -->
- Batch 1-16 checks. Prioritize previews with `commands[].reserve_output_bytes`. Check `reserve_shortfall_bytes` and `warnings`.
- For literal argv use `{"program":"node","args":["--version"]}`. Set `shell`/`login` only on scripts in mixed batches. Matching `mutex` tags serialize (case-insensitive).
- After handoffs exit, `resume_id` runs unstarted nodes only. Check `verify_summary` and `log_id`.
- Page with `result_cursor` alone. No commands run.
- `$OUT_<id>` is trimmed text (16 KiB each, 24 KiB total). `$FILE_<id>` above 4 KiB or on overflow. Set producer `raw_file:true` for exact file bytes. In `pwsh` use `$env:OUT_<id>` / `$env:FILE_<id>`.
- `after` requires success, `after_any` exit. `inputs:["id"]` needs complete stdout even on failure. Omit to infer direct references only from those dependencies. `inputs:[]` skips transfer.
- `finally:true` forbids `after` and survives `fail_fast`. Cancellation, handoff, deadlines or missing inputs can block cleanup.

## `log_read` — Log paging

Use `failure_context:true` with one ID for errors, drift and rerun hints. Set `options.encoding` to decode. Replay `cursor.tool` with `cursor.arguments` until `complete` or use `read_hint`. `remaining` counts readable bytes. `omitted` samples jump by @byte (`offset_bytes` or `stderr_offset_bytes`).

## `job_start` — Background commands

Keep `job_id` on this connection.

## `job_write` — Interactive stdin

After `interactive:true`, send `job_id` and `stdin` including newlines. End with `close_stdin:true`. Check `bytes_written` on timeout or cancellation. Never replay partial input.

## `job_wait` — Continue a handoff

<!-- agyrs:host=codex -->
Search for `agyrs job_wait`.
<!-- agyrs:end -->

Use `job_ids` and `mode:"any"` or `"all"` with one `wait_ms`. Check `condition_met` and exits. One `job_id` reads output or readiness. Resume at the last safe offset. `timeout_ms` persists. Never poll via sleep. `JOB_NOT_FOUND` with `status_known:false` means unknown outcome.

## `job_list` — Find active jobs

Recover active jobs on this connection.

## `job_kill` — Stop jobs

Stop only intended IDs on this connection.

## Windows diagnostics

Read-only (`--json`) via `agyrs doctor`, `agyrs port-listeners <PORT>` or `agyrs port-listeners --all --process node`. For files or dirs use `agyrs file-locks "<ABS_PATH>"` (`--max-depth` 0–8, default 1).
