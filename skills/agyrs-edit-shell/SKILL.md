---
name: agyrs-edit-shell
description: Atomic edits, rename_symbol, code_actions, checkpoint, verify_delta, Windows exec, exec_batch, log_read, job_* and CLI diagnostics.
---

# agyrs-edit-shell

Always pass absolute `cwd` where supported. Host editor requirements take precedence. Never mutate in Plan Mode.
<!-- agyrs:host=codex -->
In Codex, discover tools with `agyrs` and the tool name. If native `apply_patch` is required, group coordinated changes in one call and skip `apply_edits` even for previews. Check the checkpoint receipt. If missing, confirm with `read_slices` and report rollback evidence.
<!-- agyrs:end -->

## `apply_edits` — Atomic edits

- Anchor disjoint edits on one original snapshot. No chaining or line-only edits. Use `target` + `replacement` or `hunks[]`. `insert` and `end_target` use whole lines. `symbol` scopes literals. Group operations in `symbol_edits[]`.
- For JSON, JSONC or TOML use `config_path` (JSON Pointer to an existing value) and a literal `replacement`. Group keys in `hunks[]`.
- `create` with `overwrite:true` blocks truncation placeholders when dropping half or more of 60+ lines. Use `hunks` for partial edits. For intentional replacement set `allow_truncation:true` on that edit.
- Pass the 12-hex source `rev` as `expected_rev`. Unique stale hunks can rebase unless `strict_rev:true`. `syntax_check:"strict"` blocks new errors. Check callers on `[api-impact: ...]`.
- Preview 3+ files, renames, deletes and structural edits with `dry_run:true` and `show_diff:true`. Keep `best_effort:false` for related writes.
- Commit with `plan_id`, original edits and options minus `dry_run`. With `edits_cached:true`, omit `edits` for up to 5 min on the same server, workspace and session. Resend on cache miss. Preview again on drift. You may add `auto_mark:true` for `first-write`. Check inventory gaps.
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

Requires local LSP. Preview with `dry_run:true`. Repeat with `plan_id` for strict CAS (`strict_rev:true` by default). Supports `auto_mark`, session rollback and index invalidation.

## `checkpoint` — Session rollback

- Mark before coordinated undo or attribution. Workspace and session journals in `PLUGIN_DATA` survive `--hot-reload`.
<!-- agyrs:host=antigravity -->
- With the plugin hooks enabled, `edit_file` / `write_file` changes join the same session timeline.
<!-- agyrs:end -->
<!-- agyrs:host=codex -->
- With managed plugin hooks enabled, `apply_patch` records one transaction per workspace and call. Check each root and any missing snapshot notices.
<!-- agyrs:end -->
- Review `diff`. Preview rollback with `dry_run:true`, then replay `plan_rev`, target, paths and force option. Refresh on drift. `force:true` previews manual edits it would overwrite.
- Check `mark` anchor, inventory (last four) and baseline separately. `changes` gives totals first. Follow `cursor.arguments` in this session. Restart on drift.

## `verify_delta` — Compare evidence

Match `cwd`/`session_id` and optional `checkpoint` or `baseline`. Use `current_id` for interleaved runs. `code+verify` only compares. Check summary, coverage, zero tests, `flaky` and sanitized `error_labels`.

## Inline checks

- Prefer one deterministic `verify` under 15s. Check `verify_cwd` and `verify_timeout_ms`. Bind custom commands in preview. With execution permission, a commit may add an allowlisted check like `git diff --check` if none was bound. `rollback_on_verify_fail:true` needs synchronous verification. Check `write`, `verify` and `rollback` before retrying.

## Atomic edit checks

- `format: true` includes AST rewrites, requires execution permission and preserves BOM/encoding/EOL before locks. Syntax checks cover final bytes. Add `dry_run:true` and `preview_format:true` for a formatted preview. Drop both on commit with `plan_id`.
- `tests: "zero"` means compilation only. `verify_record:true` retains synchronous evidence.

## Windows runtimes

- Use `bash` by default (Git Bash, MSYS path conversion off, `cygpath -m` for native args), `pwsh` for PowerShell objects, `python` for data. Each call starts fresh.
- Shell output, logs and check results are **not masked**. Avoid printing secrets. Redact before sharing. Audit records, command previews and diagnostics stay masked.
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

- `verify_record:true` records on exit, including handoff. Save `verify_record.current_id`. `options.verify_compact` compresses builds, `options.digest:true` summarizes data. Keep `log_id`. Set `options.encoding` for UTF-16LE or GB18030.
- Without `foreground_wait_ms` in the schema the synchronous ceiling is 120,000 ms including batch deadlines.
- Use `program` and literal `args` (`[]` for none) for local `.exe`, `.cmd` or `.bat` by absolute path or `PATH` name. Omit `shell` and `login`. Admission checks name and target, blocking interpreters and wrappers. WinGet `.exe` links keep the link path in `argv[0]`.
- A missing program returns `PROGRAM_NOT_FOUND`. Batch arguments containing `"` or a newline return `SPAWN_FAILED` without shell fallback.
- File contention errors can include `locked_by` from a bounded Restart Manager lookup. Check the original exit code and output.

## `exec_batch` — Dependencies and parallelism

<!-- agyrs:host=codex -->
Search for `agyrs exec_batch`.
<!-- agyrs:end -->
- Put `{"program":"node","args":["--version"]}` in `commands[]` for literal argv. Omit `shell` and `login` on the batch and native items. Set runtimes on individual shell items.
- Set the same `mutex` identifier on commands to prevent overlap within one batch. Tags ignore case. Use `after` for ordering.
- After handoffs exit, replay the batch with `resume_id` on this connection. Only unstarted nodes run. Check reused failures for `verify_summary` and `log_id`.
- Run 1-16 commands. Read `$OUT_<id>` or `$FILE_<id>` (`raw_file:true` or spill above 4 KiB / 24 KiB total). In `pwsh` use `$env:OUT_<id>` / `$env:FILE_<id>`.
- `after` requires success, `after_any` termination. `inputs:["id"]` requires complete stdout even on nonzero exit. Omit to infer direct `OUT_`/`FILE_` references, `[]` for none. `finally:true` without `after` survives `fail_fast`. Cancellation, handoff, deadline or missing inputs can block cleanup.

## `log_read` — Log paging

Use `failure_context:true` with one ID for errors, source drift and rerun hints. `options.encoding` overrides auto decoding. Page via `cursor.tool` and `cursor.arguments` until `complete`, or use `read_hint`. `remaining` counts readable bytes.

## `job_start` — Background commands

Keep the `job_id` and use the original MCP connection.

## `job_wait` — Continue a handoff

<!-- agyrs:host=codex -->
Search for `agyrs job_wait`.
<!-- agyrs:end -->

Use `job_ids` and `mode:"any"` or `"all"` under one `wait_ms`. Check `condition_met` and exit codes. On the same connection use one `job_id` for output or readiness. Retry from the last safe offset. Explicit `timeout_ms` persists. Never poll via `sleep`/`Start-Sleep`. `JOB_NOT_FOUND` with `status_known:false` means unknown outcome.

## `job_list` — Find active jobs

List active jobs on the same MCP connection after an interruption.

## `job_kill` — Stop jobs

Stop only the intended job IDs on the original MCP connection.

## Windows diagnostics

Read-only Windows CLI diagnostics support `--json`. Use `agyrs doctor`, `agyrs port-listeners <PORT>` or `agyrs port-listeners --all --process node`. For files or directories use `agyrs file-locks "<ABS_PATH>"` (`--max-depth` 0–8, default 1). See `--help`.
