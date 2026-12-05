---
name: agyrs-shell
description: Native Rust Windows shell server (Git Bash, PowerShell 7, Python and WSL 2) with foreground handoff, bounded paging, background jobs and native Windows diagnostics.
---

# agyrs-shell

Native Windows shell server for Git, builds, tests, scripts and native programs. Runs outside any sandbox with full user permissions (no filesystem sandbox). One-shot CLI runs (`agyrs exec --stdin-json`) execute directly from the terminal without MCP confirmation.

## Runtime Selection

| Scenario | Call shape | Notes |
| :--- | :--- | :--- |
| Windows project: Git, builds, tests, native CLI | `{"command":"git status --short","cwd":"D:/projects/demo"}` | Default `shell: "bash"`. Write Bash directly (no `env` param); pass `login: true` at top level. |
| PowerShell 7, COM/CIM, bulk file walks/stats | `{"shell":"pwsh","cwd":"D:/repo","command":"..."}` | Prefer `pwsh`, `python`, or `rg`/`fd` over subprocesses in Bash loops. |
| Python scripts, structured text/data transforms | `{"shell":"python","cwd":"D:/repo","command":"..."}` | Runs with `-X utf8 -u`; pass up to 1 MiB UTF-8 via `stdin` (pipe closes after write). |
| Linux filesystem, Linux toolchains, explicit WSL | `{"shell":"wsl","cwd":"/home/me/app","command":"..."}` | Check guest first with `agyrs wsl-doctor --json`. Wait for services via `ready.text`; collect shutdown logs via `job_kill` with `graceful_ms` then `log_read` on original `job_id`. |

**Path & env rules**:
- Each call starts a fresh process; set `cwd` to the project and use relative paths.
- Native switches like `/probe` pass literally (`MSYS_NO_PATHCONV=1` by default); convert Windows paths for native tools with `cygpath -m` / `cygpath -w`.
- Plugin installs enable `AGYRS_SHELL_SCRUB_ENV=1` by default to scrub credential-shaped host vars from child processes; use `AGYRS_SHELL_PRESERVE_ENV` (or `scripts/sync-plugin.ps1 -PreserveEnv "GH_TOKEN,..."`) for allowlisted exceptions, or `-ScrubEnv:$false` to opt out.
- Commands that depend on dynamic host-injected session tokens (such as `ANTIGRAVITY_*`) or perform remote/irreversible operations (`git push`, history rewrites, bulk deletes, global config edits) should run on the host's built-in `run_command` rather than inside `exec`.

## Output & Filtering

- Inspect `exit_code`, plus optional `error_code`, `hint`, and `read_hint`. On truncated failures, check `stderr_tail` / `stdout_tail`.
- Set `AGYRS_SHELL_COMPACT_DEFAULT=1` to default to compact replies (add `AGYRS_SHELL_STRUCTURED_CONTENT=0` and `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=9216`—set by default in the unified plugin, or any value in `1024..=9800` such as `4096`—to activate compact text-only screen fitting); set `AGYRS_SHELL_COMPACT_DEFAULT=0` for full fields.
- Put preview/decoding/filtering flags under `options`: `output_encoding` (`auto`, `utf-16le`, `gb18030`), `merge_stderr`, `strip_ansi`, `max_output_bytes`, `tail_bytes`, `tail_lines`, `filter_regex`, `context_lines`, `case_insensitive`, plus `verify_compact` (under `options` on `exec`/`exec_batch`/`log_read`, or top-level `verify_compact: true` on `job_wait`).

| Goal | Exact `options` shape | Notes |
| :--- | :--- | :--- |
| Compact noisy builds/tests (`exec` / `exec_batch` / `log_read`) | `{"options":{"verify_compact":true}}` | Compacts build/test output (with first-error source context) while keeping `log_id` (and propagates across `exec` foreground handoff); cannot be combined with `filter_regex`, `tail_lines`, or `tail_bytes`. |
| Search newest matching lines (`log_read`) | `{"options":{"tail_lines":200,"filter_regex":"ERR","max_matches":50}}` | `max_matches` is supported only on `log_read` (omit it on `exec`/`exec_batch`). Omit stream byte cursor for latest matches; pass an explicit cursor (including `0`) to search forward from that offset. |
| Page a compact text-only retained log | `log_read` `{"log_id":"...","stream":"stdout","offset_bytes":0,"options":{"tail_bytes":4096}}` | Active when `AGYRS_SHELL_COMPACT_DEFAULT=1`, `AGYRS_SHELL_STRUCTURED_CONTENT=0`, and `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES` is in `1024..=9800` (unified plugin default `9216`). Follow `read_hint` when present (including `offset_bytes` line-start jumps and suggested `tail_bytes`). Use `stderr_offset_bytes` for separate stderr; merged output uses `stdout`. |

## Batches & Background Jobs

| Need | Tool & key parameters |
| :--- | :--- |
| Combine 2–16 independent commands (up to 8 concurrent) or sequential gates | `exec_batch` (1–16 `commands[]`) with `omit_passing_output: true` (suppress clean stdout while keeping `log_id`) and `fail_fast`. For sequential gates, pass `concurrency: 1`, `fail_fast: true`, `omit_passing_output: true`. Check `failure_summary`, `success_log_summary`, `not_started_summary` (`{ index, error_code }`), and `handoff_summary` by 0-based `index`. |
| Chain dependent short steps or control foreground handoff | `exec` chaining dependent steps with `&&` or multi-line scripts in one call; set `foreground_wait_ms` (`0`–`120000`) before background handoff. On handoff, call `job_wait` `{"job_id":"..."}` instead of rerunning. |
| Explicit background service (up to 16 concurrent) | `job_start` with optional `ready.text`, Windows `ready.port`, and early-abort guards (`ready.abort_on_text` / `ready.abort_on_error: true`). |
| Observe running job | `job_wait` with `wait_for_output: true` (incremental bytes), `ready` (wait for a marker or owned port), pure abort-only wait (`ready: {"abort_on_error": true}` or `abort_on_text`), or `verify_compact: true` to compact build/test logs immediately on exit. |
| Inspect or stop owned process trees | `job_list` (includes `active_total` for live descendants) and `job_kill` (`job_id` or `job_ids`, optional `graceful_ms`, `discard`). |

## Diagnostics & One-Shot CLI

In the default unified plugin configuration (`mcpServers.agyrs`), only the 7 stateful execution/job shell tools are registered on MCP alongside the 7 code tools (`exec` eager; `exec_batch`, `log_read`, `job_*` lazy), while the 4 stateless diagnostics run via the native CLI for zero MCP schema overhead.

- **Diagnostics via CLI** (run `agyrs` from `PATH`, or `~/.gemini/config/plugins/agyrs/bin/agyrs.exe`):
  ```bash
  agyrs doctor --json                                 # optional: --cwd <DIR> --which <CMD> --which-shell bash|pwsh
  agyrs wsl-doctor --json                             # optional: --cwd <DIR>
  agyrs port-listeners <PORT> --check-excluded --json # find Windows TCP listeners + excluded ranges
  agyrs file-locks "<ABS_PATH>" --json                # find up to 16 processes holding file handles
  ```
- **MCP mode & subsetting**: Start the server with `--tools <csv>`, `--eager-tools <csv|none>`, `--read-only`, or `--workspace <DIR>`. For diagnostics, use the CLI commands above.
- **MCP log resources (`agyrs-shell://logs/{id}`)**: Default `resources/read` calls without `?limit=` cap to `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES` (`9216 B` in the plugin, `16 KiB` standalone) with a continuation hint; pass explicit `?offset=<N>&limit=<N>` (up to `1 MiB`) or use `log_read` to page larger logs.
- **Other direct CLI commands** (no MCP session): `agyrs schema [TOOL] [--pretty]`, `agyrs audit` (and `audit clean`), or `agyrs exec` in one of three mutually exclusive modes: named flags (`--command ... --shell bash --cwd ... --tail-bytes ... --output-encoding ...`), a single positional JSON argument, or `--stdin-json` / `-` (add `--pretty` for indented JSON and `--log-dir DIR` to stream full raw stdout/stderr).

## High-Yield Patterns & Anti-Patterns

**High-yield workflows**:
1. **Minimize round-trips (batch or chain)**: combine 2–16 independent commands into one `exec_batch` (`omit_passing_output: true`); chain dependent short steps with `&&` or multi-line scripts in one `exec`.
2. **Sequential multi-stage gates**: run ordered checks in one `exec_batch` with `concurrency: 1`, `fail_fast: true`, `omit_passing_output: true` so passing stages stay compact, later stages skip on failure, and `log_id` handles stay retained.
3. **Bounded large-output reads**: follow `read_hint` byte offsets/page budgets on truncated logs.
4. **Managed background services**: `job_start` with `ready.text` (or Windows `ready.port`) -> run client/test calls -> `job_kill` with `graceful_ms` -> `log_read` on the original `job_id` to inspect shutdown logs.

**Anti-patterns**:
- Do not issue many back-to-back single-command `exec` calls when commands can be batched in `exec_batch` or chained with `&&` / multi-line scripts in one `exec`.
- Do not poll running background jobs with standalone `sleep` / `Start-Sleep`; wait with `job_wait` on the `job_id`.
- Do not blindly replay mutating commands (or switch shells to re-run) after a spawned process times out, is cancelled, or crashes (e.g. Windows `0xC0000142`); inspect filesystem/git/service state first.
- Do not rerun a command after foreground handoff (`job_id` returned); continue with `job_wait` or `log_read`.
