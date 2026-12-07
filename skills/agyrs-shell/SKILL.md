---
name: agyrs-shell
description: Windows shell MCP server (bash/pwsh/python/wsl) with foreground handoff, log_read paging, job_* management, and CLI host diagnostics.
---

# agyrs-shell

Native Windows shell server for Git, builds, tests, scripts and native programs (runs outside any sandbox with full user permissions; one-shot CLI `agyrs exec --stdin-json` runs directly without MCP confirmation).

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
- Compact text-only screen fitting activates with `AGYRS_SHELL_COMPACT_DEFAULT=1`, `AGYRS_SHELL_STRUCTURED_CONTENT=0`, and `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=9216` (plugin default; valid range `1024..=9800`; set `AGYRS_SHELL_COMPACT_DEFAULT=0` for full fields).
- Pass decoding/filtering flags under `options`: `encoding` (`auto`/`utf-16le`/`gb18030`), `merge_stderr`, `strip_ansi`, `max_output_bytes`, `tail_bytes`, `tail_lines`, `filter_regex`, `context_lines`, `case_sensitive` (default `true`; pass `false` for case-insensitive), and `verify_compact` (top-level `verify_compact: true` on `job_wait`). Tool-level errors (`JOB_NOT_FOUND`, `LOG_NOT_FOUND`, `CWD_REQUIRED`) set `isError: true`, while child command non-zero `exit_code` returns `isError: false`.

| Goal | Exact `options` shape | Notes |
| :--- | :--- | :--- |
| Compact noisy builds/tests (`exec` / `exec_batch` / `log_read`) | `{"options":{"verify_compact":true}}` | Compacts output + first-error context while keeping `log_id` (propagates across handoff); mutually exclusive with `filter_regex`/`tail_*`. |
| Search newest matching lines (`log_read`) | `{"options":{"tail_lines":200,"filter_regex":"ERR","max_matches":50}}` | `max_matches` is `log_read`-only. Omit byte cursor for latest matches; pass cursor (including `0`) to search forward. |
| Page retained compact log | `log_read` `{"log_id":"...","stream":"stdout","offset_bytes":0,"options":{"tail_bytes":4096}}` | Active in compact mode (`1024..=9800`, unified plugin default `9216`). Follow `read_hint` (`offset_bytes` / `tail_bytes`); use `stderr_offset_bytes` for separate stderr. |

## Batches & Background Jobs

Each `commands[]` item can override individual `options` fields. Unspecified fields inherit the batch defaults. Use `verify_compact: "on_fail"` for ordinary previews on success and compact diagnostics on failure.

| Need | Tool & key parameters |
| :--- | :--- |
| Combine 2–16 independent commands (up to 8 concurrent) or sequential gates | `exec_batch` (1–16 `commands[]`) with `omit_passing_output: true` (keeps `log_id`) and `fail_fast`. Sequential gates: `concurrency: 1`, `fail_fast: true`, `omit_passing_output: true`. Inspect `failure_summary`, `success_log_summary`, `not_started_summary`, `handoff_summary` by 0-based `index`. |
| Chain dependent steps or control handoff | Chain with `&&` / multi-line script in one `exec`; set `foreground_wait_ms` (`0`–`120000`). On handoff, continue with `job_wait` `{"job_id":"..."}` instead of rerunning. |
| Explicit background service (up to 16 concurrent) | `job_start` with `ready.text`, Windows `ready.port`, and early-abort guards (`ready.abort_on_text` / `ready.abort_on_error: true`). |
| Retry a timed-out text readiness wait | Repeat `job_wait` with the same `job_id` and `ready`. Copy the returned `offset_bytes` and/or `stderr_offset_bytes` into the request, including zero. These offsets retain partially matched markers. |
| Observe or stop running jobs | `job_wait` (`wait_for_output`, `ready`, pure abort wait, or `verify_compact: true`); `job_list` (`active_total`); `job_kill` (`job_id`/`job_ids`, `graceful_ms`, `discard`). |

## Diagnostics & One-Shot CLI

Default unified plugin registers the 7 stateful shell MCP tools (`exec` eager; `exec_batch`, `log_read`, `job_*` lazy), keeping 4 stateless diagnostics on CLI (zero MCP schema overhead):

```bash
agyrs doctor --json                                 # optional: --cwd <DIR> --which <CMD> --which-shell bash|pwsh
agyrs wsl-doctor --json                             # optional: --cwd <DIR>
agyrs port-listeners <PORT> --check-excluded --json # Windows TCP listeners + excluded ranges
agyrs file-locks "<ABS_PATH>" --json                # up to 16 processes holding file handles
```

- **MCP subsetting & log paging**: Start with `--tools`, `--eager-tools`, `--read-only`, or `--workspace <DIR>`. Compact screen previews cap to `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES` (`9216 B` in the plugin, `16 KiB` standalone); use `log_read` (supporting `options.encoding` `auto|utf-16le|gb18030` on retained bytes) and `job_wait` (`offset_bytes` / `stderr_offset_bytes`, with auto diagnostic tail on `ready` timeouts) for paging.
- **Direct CLI**: `agyrs schema [TOOL] [--pretty]`, `agyrs audit [clean]`, or `agyrs exec` (mutually exclusive: named flags, single JSON arg, or `--stdin-json` / `-`; optional `--pretty`, `--log-dir DIR`).

## Anti-Patterns

- Never poll background jobs with `sleep` / `Start-Sleep`; wait with `job_wait`.
- Never blindly replay mutating commands (or switch shells) after timeout, cancellation, or crash (e.g. `0xC0000142`); inspect filesystem/git/service state first.
- Never issue many back-to-back single `exec` calls when commands can batch in `exec_batch` or chain in one `exec`, and never rerun a handed-off command.
