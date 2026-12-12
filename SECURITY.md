# Security Policy

## Security Model & Trust Boundary

`agyrs` bundles two distinct native Rust engines with different local privilege boundaries. Understand both before connecting them to an MCP client:

### 1. Code Engine (`agyrs` — Windows)

- **Default workspace write confinement & read-only directories**: `apply_edits` blocks writes, renames, deletions, and `verify_cwd` escapes outside workspace `cwd` and authorized writable roots (including `../`, out-of-bounds absolute paths, and symlink escapes) at stage 0 with `[effects: none]`. Cross-workspace writes and `verify_cwd` require explicit opt-in via repeatable `--writable-dir <DIR>`, `AGYRS_WRITABLE_DIRS`, multi-root host workspace siblings, or `AGYRS_ALLOW_OUTSIDE_CWD=1` (with `--read-only-dir` / `AGYRS_READ_ONLY_DIRS` always taking precedence). All workspace, `.git`, and read-only boundaries are re-verified while holding transaction and file locks immediately before disk commit to block plan-to-commit TOCTOU symlink swaps; for built-in `edit_file|write_file`, `PreToolUse` (`hook-pre-tool`) enforces the same workspace `.git` and read-only directory policies.
- **Hardened read-only Git execution**: `batch_search` (`type: "git"`), `agyrs diff-impact`, and `snapshot` reject mutating Git subcommands and hostile flags (`--ext-diff`, `--textconv`, `-c`, etc.), inject `--no-ext-diff` / `--no-textconv` and `GIT_LFS_SKIP_SMUDGE=1`, and pass environment-level `GIT_CONFIG_COUNT` overrides plus a zero-subprocess scan of repository `.git/config` (and `config.worktree` / `[include]`) to neutralize arbitrary execution sinks (`core.fsmonitor`, `core.sshCommand`, `core.hooksPath`, `diff.external`, `diff.*.textconv`, `filter.*.smudge/clean/process`, `credential.helper`, `gpg.program`, etc.) in untrusted repositories.
- **MCP ToolAnnotations, `--read-only`, fail-closed bool env vars & `2026-07-28` dual-era stdio**: All 19 registered MCP tools (15 enabled in the default unified surface + 4 opt-in `job_*` tools) publish complete 4-hint MCP `ToolAnnotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`, dynamically cleared on `apply_edits` and `rename_symbol` when command execution is disabled), `--read-only` restricts tools, `instructions`, and skill prompts/resources strictly to read-only operations, invalid boolean environment switches (`AGYRS_SHELL_SCRUB_ENV`, `AGYRS_HOT_RELOAD`, etc.) fail closed at startup rather than defaulting open, and MCP `2026-07-28` (`server/discover` + `_meta["io.modelcontextprotocol/protocolVersion"]`) operates statelessly with `--workspace <DIR>` / `AGYRS_WORKSPACE` without emitting server-initiated `roots/list` requests.
- `--profile code+verify` adds comparison only. `verify_delta` accepts neither commands nor caller-supplied evidence. Authorized `verify --record` and synchronous `apply_edits` with `verify_record` store hashed fingerprints, not command text or logs, under the private checkpoint scope. Session IDs select history, not execution permissions.
- **Zero `unsafe` code**: All code-engine crates enforce `unsafe_code = "forbid"` with zero `#[allow(...)]` suppressions in production code.
- **Private external `PLUGIN_DATA` persistence (no repo pollution)**: Workspace indexes and AST caches run in process memory, while the persistent incremental disk index catalog cache (`AGYRS_INDEX_DISK_CACHE`, `PLUGIN_DATA/index-cache`), `workspace + session` rollback checkpoints (`PLUGIN_DATA`), large-output read-only spill files (`PLUGIN_DATA/results`), and lifecycle hook state (`PLUGIN_DATA/hook-state`) live strictly in private user storage outside user repositories (`AGYRS_PLUGIN_DATA` / `PLUGIN_DATA` / `%LOCALAPPDATA%\agyrs\data`) without ever writing hidden `.agyrs` files into user repositories.

### 2. Windows Shell & Diagnostics Engine (`agyrs` — Windows Only)

- **No filesystem sandbox**: Commands run with the full privileges of the Windows user account that started `agyrs.exe`. For read-only inspection/diagnostics sessions, start the server with `--read-only` (filters the selected surface to read-only tools).
- With `--profile code` or a selection that hides `exec`, `exec_batch` and `job_start`, edits requesting inline verification or `format: true` are rejected before the first write (`[effects: none]`). `dry_run` preview requests can still show the proposed diff.
- **Client-side confirmation & MCP `2026-07-28` dual-era stdio**: All 7 shell tools (3 enabled by default in the unified profile + 4 opt-in `job_*`) declare complete 4-hint MCP `ToolAnnotations`, and whether an MCP tool call requires explicit user approval is controlled by your host MCP client (Antigravity). MCP `2026-07-28` clients (`server/discover`) never receive server-initiated `roots/list` requests and can pin a default directory via `--workspace <DIR>` or `AGYRS_SHELL_DEFAULT_CWD`. One-shot CLI runs (`agyrs exec --stdin-json`) execute directly in your terminal without client confirmation.
- **Command output**: agyrs does not mask credentials in stdout, stderr, summaries, job logs or verification results. Treat these as sensitive, avoid printing secrets and configure redaction in the host before sharing them. A model proxy may not cover local logs or standalone CLI use.
- **Child environment & `HOST_APPROVAL_REQUIRED` gate**: Codex sets `AGYRS_SHELL_SCRUB_ENV=1`; the CLI and Antigravity default to `0`. Pass `scripts/sync-plugin.ps1 -ScrubEnv` for Antigravity (optionally paired with `-PreserveEnv <csv>` / `AGYRS_SHELL_PRESERVE_ENV`) to scrub credential-shaped environment variables from child processes. This does not filter output. High-risk remote/irreversible commands (such as `git push`, `git reset --hard`, force deletes, or protected/global config mutations) and `ANTIGRAVITY_*` host-token commands are intercepted natively by the built-in `HOST_APPROVAL_REQUIRED` gate and handed off to the host for confirmation.
- **Audit redaction**: Rotating JSONL audit logs (`%LOCALAPPDATA%\agyrs-shell\audit.jsonl`, 5 MiB rotation) and diagnostic command previews automatically redact PEM private keys, known token prefixes, JWTs, Bearer/Basic headers, URL credentials, and credential-shaped assignments, and omit raw Python inline source.
- **Process & handle isolation**: Windows child processes are launched via `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (preventing MCP stdio handle leakage), per-command `Job Object` boundaries, and a server-level `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` safeguard. `unsafe` Rust is strictly confined to `crates/agyrs-win32/src/win32/` with RAII handle wrappers and enforced by workspace `unsafe_code = "forbid"` (`#![deny(unsafe_code)]` in `crates/agyrs-win32/src/lib.rs`) + automated `crates/agyrs-shell/tests/architecture.rs` elsewhere.

Windows Shell verification, including post-edit verification, uses the command policy of `exec`. The Shell environment builder always excludes `ANTIGRAVITY_*`, regardless of the scrub and preserve settings. A truncated pre-edit Hook checks the recovered path or rejects the request if no target can be established. These checks are not a sandbox.

## Supported Versions

| Version | Supported |
| :--- | :---: |
| `4.x` | Yes |
| `< 4.0.0` | No |

## Reporting a Vulnerability

If you discover a security vulnerability (for example: workspace boundary escape, read-only Git bypass, audit redaction bypass, Win32 handle/process-tree escape, or protocol DoS), **please do not open a public issue with exploit details**.

Instead, report it privately via GitHub Security Advisories:

- Open the **Security** tab of `https://github.com/sbtxdy/agyrs` and click **Report a vulnerability**.

Please include:

1. A clear description of the issue and affected component (`agyrs` code engine, shell/diagnostics engine, CLI, or plugin installer).
2. Minimal reproduction steps (OS version, runtime/subcommand, and invocation arguments).
3. Impact assessment and, if known, a suggested mitigation.

We aim to acknowledge reports within 72 hours and coordinate a fix before public disclosure.
