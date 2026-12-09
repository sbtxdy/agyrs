---
name: agyrs-shell
description: Windows shell MCP server (bash/pwsh/python/wsl) with foreground handoff, log_read paging, job_* management, and CLI host diagnostics.
---

# agyrs-shell

Native Windows shell server for Git, builds, tests, scripts and native programs (runs outside any sandbox with full user permissions; one-shot CLI `agyrs exec --stdin-json` runs directly without MCP confirmation).

Check the current session's `tools/list` before using any MCP route in this guide. If a follow-up tool is unavailable, use a reachable option in the receipt or ask the operator of the originating process for its output.

## Runtime Selection

| Scenario | Call shape | Notes |
| :--- | :--- | :--- |
| Windows: Git, builds, tests, native CLI | `{"command":"git status --short","cwd":"D:/projects/demo"}` | Default `shell: "bash"`; pass `login: true` at top level. |
| PowerShell 7, COM/CIM, bulk walks/stats | `{"shell":"pwsh","cwd":"D:/repo","command":"..."}` | Prefer `pwsh`/`python`/`rg`/`fd` over subprocesses in Bash loops. |
| Python scripts, structured data transforms | `{"shell":"python","cwd":"D:/repo","command":"..."}` | Runs `-X utf8 -u`; up to 1 MiB UTF-8 via `stdin` (pipe closes after write). |
| Linux filesystem / toolchains / explicit WSL | `{"shell":"wsl","cwd":"/home/me/app","command":"..."}` | Check guest via `agyrs wsl-doctor --json`. Wait via `ready.text`; collect shutdown logs via `job_kill` (`graceful_ms`) → `log_read` on original `job_id`. |

**Path & env rules**:
- Every call starts a fresh process; set `cwd` and use relative paths.
- Native switches like `/probe` pass literally (`MSYS_NO_PATHCONV=1` default); convert paths with `cygpath -m` / `cygpath -w`.
- Plugin installs enable `AGYRS_SHELL_SCRUB_ENV=1` by default (scrubs credential-shaped host vars); allowlist exceptions via `AGYRS_SHELL_PRESERVE_ENV` (`sync-plugin.ps1 -PreserveEnv "GH_TOKEN,..."`) or opt out with `-ScrubEnv:$false`. Boolean env flags (`AGYRS_SHELL_SCRUB_ENV`, `AGYRS_SHELL_REQUIRE_CWD`, `AGYRS_HOT_RELOAD`, etc.) fail closed on startup if set to an invalid value.
- Route commands needing `ANTIGRAVITY_*` host tokens or remote/irreversible ops (`git push`, history rewrites, bulk deletes, global config edits) to built-in `run_command`.

## Output & Filtering

- Inspect `exit_code`, `error_code`, `hint`, `read_hint`, and on truncated failures `stderr_tail` / `stdout_tail`.
- Inspect the tool schema for its decoding, filtering and preview options. A nonzero child `exit_code` is a command outcome. An MCP `isError` can indicate an invalid request or missing job/log handle.

| Goal | Exact `options` shape | Notes |
| :--- | :--- | :--- |
| Compact noisy builds/tests (`exec` / `exec_batch` / `log_read`) | `{"options":{"verify_compact":true}}` | Compacts output + first-error context while keeping `log_id` (propagates across handoff); mutually exclusive with `filter_regex`/`tail_*`. |
| Summarize structured output (`exec` / `exec_batch` / `log_read`) | `{"options":{"digest":true}}` | Structure digest for JSON/NDJSON/CSV/table/Markdown/outline/text (keeps `log_id`); mutually exclusive with `verify_compact`/`filter_regex`/`tail_*` (and offsets in `log_read`). |
| Search newest matching lines (`log_read`) | `{"options":{"tail_lines":200,"filter_regex":"ERR","max_matches":50}}` | `max_matches` is `log_read`-only. Omit byte cursor for latest matches; pass cursor (including `0`) to search forward. |
| Page retained compact log | `log_read` with the returned `log_id` | Follow `read_hint`. Separate stderr has its own byte offset. |

## Batches & Background Jobs

Each `commands[]` item can override individual `options` fields. Unspecified fields inherit the batch defaults. Use `verify_compact: "on_fail"` for ordinary previews on success and compact diagnostics on failure. Use `id`, `after`, and `after_any` for DAG dependencies and pass outputs via `$OUT_<id>` or `$FILE_<id>`; `fail_fast: true` actively aborts in-flight items and skips remaining ones.

| Need | Tool & key parameters |
| :--- | :--- |
| Batch independent checks | Use `exec_batch`. For sequential gates set `concurrency: 1` and `fail_fast: true`. Inspect each item's result and continue handed-off jobs by ID. |
| Continue a handed-off command | Pass its original `job_id` to `job_wait`. The default process timeout clears on handoff. An explicit `timeout_ms` keeps running. |
| Wait for a service | Use `job_start` with `ready.text` or Windows `ready.port`. Set `ready.abort_on_text` or `ready.abort_on_error` for early failure. |
| Retry a text-readiness wait | Use the same `job_id` and `ready` query. Keep the last known safe starting byte offsets, including zero. A timeout's diagnostic tail or ordinary log-page end can lie inside a split marker. |
| Inspect or stop a job | Check the session's `tools/list` first. Use `job_list` for the available summary, `job_wait` to wait, or `job_kill` to stop an authorized job. |

## Diagnostics & One-Shot CLI

Run Windows diagnostics from the CLI.

```bash
agyrs doctor --json                                 # optional: --cwd <DIR> --which <CMD> --which-shell bash|pwsh
agyrs wsl-doctor --json                             # optional: --cwd <DIR>
agyrs port-listeners <PORT> --check-excluded --json # Windows TCP listeners + excluded ranges
agyrs file-locks "<ABS_PATH>" --json                # up to 16 processes holding file handles
```

- **Filtered sessions**: With only `job_list`, report the available summary. Job and log IDs belong to their originating MCP process. For unavailable details, request output from an authorized operator of that process. A new process cannot look up the old ID.
- **Direct CLI**: `agyrs schema [TOOL] [--pretty]`, `agyrs audit [clean]`, or `agyrs exec` (mutually exclusive: named flags, single JSON arg, or `--stdin-json` / `-`; optional `--pretty`, `--log-dir DIR`).

## Anti-Patterns

- Never poll background jobs with `sleep` / `Start-Sleep`; wait with `job_wait`.
- Never blindly replay mutating commands (or switch shells) after timeout, cancellation, or crash (e.g. `0xC0000142`); inspect filesystem/git/service state first.
- Never issue many back-to-back single `exec` calls when commands can batch in `exec_batch` or chain in one `exec`, and never rerun a handed-off command.
