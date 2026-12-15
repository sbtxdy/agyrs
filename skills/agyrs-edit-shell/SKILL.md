---
name: agyrs-edit-shell
description: Atomic edits, rename_symbol, code_actions, checkpoint, verify_delta, Windows exec, exec_batch, log_read, job_* and CLI diagnostics.
---

# agyrs-edit-shell

Always pass absolute `cwd` when the tool accepts it. Host editor requirements take precedence, even for multi-file edits. Never mutate in Plan Mode.
<!-- agyrs:host=codex -->
In Codex, discover deferred tools with `agyrs` plus the tool name. If native `apply_patch` is required, use one call per coordinated change and skip `apply_edits` even for previews. Check the checkpoint receipt. If missing, confirm values with `read_slices` and report available rollback evidence.
<!-- agyrs:end -->

## `apply_edits` — Atomic edits

- Anchor disjoint edits on the original snapshot. No chaining or line-only edits. Choose `target` + `replacement` or `hunks[]`. `insert` and `end_target` use whole lines. `symbol` scopes literal hunks. Use `symbol_edits[]` for multiple operations.
- For JSON, JSONC or TOML set `config_path` to an existing value's JSON Pointer and `replacement` to a value literal.
- `create` with `overwrite:true` blocks a replacement containing a truncation placeholder if it removes at least half the lines from a file of 60+ lines. Use `hunks` for partial edits. For an intentional full replacement, set `allow_truncation:true` on that edit.
- Pass the 12-hex source `rev` as `expected_rev`. Unique stale hunks can rebase unless `strict_rev:true`. `syntax_check:"strict"` blocks new errors. Check callers on `[api-impact: ...]`.
- Preview 3+ files, renames, deletes and structural edits with `dry_run:true` and `show_diff:true`. Keep `best_effort:false` for related writes. Replay edits and options with `plan_id` and omit `dry_run`. `auto_mark:true` requests `first-write`. Check inventory gaps.
- AST defaults to all hits (1,000/file). `ast.expected_matches` checks the total before `ast.match_id` selects one. `$X` preserves source, `$$` emits `$`. Strict syntax and revisions required. No overlaps, best effort or live LSP preview.

### Effect Receipt Recovery

Check `structuredContent.write`, `syntax` and `rollback`. Syntax checks omit builds. Reuse committed `revisions[path]` or zero-based `revisions_by_index`. Reread `revisions_omitted` paths.

Report disk state and diagnostics on failure. Receipts alone leave cause unknown. Check diff and baseline.

| Receipt | Meaning & Required Action |
| :--- | :--- |
| `[effects: none]` | No retained changes. Inspect `write` and `rollback` to distinguish preview, rejection and clean rollback. |
| `[effects: applied]` | Edits are on disk; **never** re-apply edits. Fix forward and re-run checks. |
| `[effects: partial]` | Partial `best_effort: true` commit; inspect per-file results and retry only failed files. |
| `[effects: unknown]` | Inspect disk / `git diff` before retrying. |
| CAS conflict | Re-read from disk first. Never patch via `sed`/`perl`/`python`. |

Declared sibling workspace roots are in scope. Other external writes require explicit authorization; do not broaden permissions to retry.

## `code_actions` — Semantic fixes

Review the LSP diff. Repeat selection and `action_id` for strict CAS. `dry_run:true` only previews. Refresh stale actions. Never run LSP commands or resource operations manually.

## `rename_symbol` — Semantic rename

Preview with `dry_run:true`. Cross-file rename requires a local LSP. CAS edits support session rollback and index invalidation.

## `checkpoint` — Session rollback

- Mark before coordinated undo or attribution. Workspace and session journals in `PLUGIN_DATA` survive `--hot-reload`.
<!-- agyrs:host=antigravity -->
- With the plugin hooks enabled, `edit_file` / `write_file` changes join the same session timeline.
<!-- agyrs:end -->
<!-- agyrs:host=codex -->
- With managed plugin hooks enabled, `apply_patch` records one transaction per workspace and call. Check each root and any missing snapshot notices.
<!-- agyrs:end -->
- Review `diff`, preview rollback with `dry_run:true`, then replay `plan_rev`, target, paths and force option. Refresh stale evidence. `force` can overwrite manual edits.
- Check `mark` anchor, inventory (last four) and baseline separately. `changes` gives totals first. Follow `cursor.arguments` in this session. Restart on drift.

## `verify_delta` — Compare evidence

Match `cwd`/`session_id` and optional `checkpoint` or `baseline`. Select interleaved runs with `current_id`. `code+verify` only compares. Check missing summaries, incomplete captures and zero tests.

## Inline checks

- Prefer inline `verify` for one deterministic check under 15s. See the schema for `verify_cwd` and `verify_timeout_ms`. Inspect `write`, `verify` and `rollback` before retrying.

## Atomic edit checks

- `format: true` requires execution permission, precedes locks and preserves BOM/encoding/EOL. Syntax checks cover final bytes. Excludes AST rewrites. For a formatted preview add `dry_run:true` and `preview_format:true`. Remove both on commit with `plan_id`.
- `tests: "zero"` means compilation only. For synchronous checks use `rollback_on_verify_fail: true` to restore edits or `verify_record: true` to retain evidence.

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

- `verify_record:true` records on exit, including handoff. Save `verify_record.current_id`. `options.verify_compact` compresses builds, `options.digest:true` summarizes data. Keep `log_id`. Set `options.encoding` for UTF-16LE or GB18030.
- Without `foreground_wait_ms` in the schema the synchronous ceiling is 120,000 ms including batch deadlines.
- Use `program` with literal `args` (`[]` for none) for a local `.exe`, `.cmd` or `.bat` by absolute path or `PATH` name. Omit `shell` and `login`. Shell interpreters and wrappers are blocked. Admission checks both the requested program and the resolved target. WinGet `.exe` links retain the link path in `argv[0]`.
- A missing program returns `PROGRAM_NOT_FOUND`. Batch arguments containing `"` or a newline return `SPAWN_FAILED` without shell fallback.

## `exec_batch` — Dependencies and parallelism

<!-- agyrs:host=codex -->
Search for `agyrs exec_batch`.
<!-- agyrs:end -->
- Put `{"program":"node","args":["--version"]}` in `commands[]` for literal argv. Omit `shell` and `login` on the batch and native items. Set runtimes on individual shell items.
- After outstanding exits, replay the batch on this connection with `resume_id`. Only unstarted nodes run.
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

Use the `CLI:` executable from `SessionStart`: `agyrs doctor --json` for readiness, `agyrs port-listeners <PORT> --json` for `EADDRINUSE`, `agyrs file-locks "<ABS_PATH>" --json` for file contention. These diagnostics are read-only and sanitized. Check options with `agyrs schema <TOOL> --pretty`.
