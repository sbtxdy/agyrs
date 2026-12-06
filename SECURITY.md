# Security Policy

## Security Model & Trust Boundary

`agyrs` bundles two distinct native Rust engines with different local privilege boundaries. Understand both before connecting them to an MCP client:

### 1. Code Engine (`agyrs` — Windows)

- **Default workspace write confinement & read-only directories**: `apply_edits` blocks writes, renames, deletions, and `verify_cwd` escapes outside workspace `cwd` and authorized writable roots (including `../`, out-of-bounds absolute paths, and symlink escapes) at stage 0 with `[effects: none]`. Cross-workspace writes and `verify_cwd` require explicit opt-in via repeatable `--writable-dir <DIR>`, `AGYRS_WRITABLE_DIRS`, multi-root host workspace siblings, or `AGYRS_ALLOW_OUTSIDE_CWD=1` (with `--read-only-dir` / `AGYRS_READ_ONLY_DIRS` always taking precedence). All workspace, `.git`, and read-only boundaries are re-verified while holding transaction and file locks immediately before disk commit to block plan-to-commit TOCTOU symlink swaps.
- **Hardened read-only Git execution**: `batch_search` (`type: "git"`), `agyrs diff-impact`, and `snapshot` reject mutating Git subcommands and hostile flags (`--ext-diff`, `--textconv`, `-c`, etc.), inject `--no-ext-diff` / `--no-textconv` and `GIT_LFS_SKIP_SMUDGE=1`, and pass environment-level `GIT_CONFIG_COUNT` overrides plus a zero-subprocess scan of repository `.git/config` (and `config.worktree` / `[include]`) to neutralize arbitrary execution sinks (`core.fsmonitor`, `core.sshCommand`, `core.hooksPath`, `diff.external`, `diff.*.textconv`, `filter.*.smudge/clean/process`, `credential.helper`, `gpg.program`, etc.) in untrusted repositories.
- **MCP ToolAnnotations, `--read-only`, fail-closed bool env vars & `2026-07-28` dual-era stdio**: All 12 MCP tools publish complete 4-hint MCP `ToolAnnotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`, dynamically cleared on `apply_edits` when command execution is disabled), `--read-only` restricts tools, `instructions`, and skill prompts/resources strictly to read-only operations, invalid boolean environment switches (`AGYRS_SHELL_SCRUB_ENV`, `AGYRS_SHELL_REQUIRE_CWD`, `AGYRS_HOT_RELOAD`, etc.) fail closed at startup rather than defaulting open, and MCP `2026-07-28` (`server/discover` + `_meta["io.modelcontextprotocol/protocolVersion"]`) operates statelessly with `--workspace <DIR>` / `AGYRS_WORKSPACE` without emitting server-initiated `roots/list` requests.
- **Zero `unsafe` code**: All 8 code-engine crates enforce `unsafe_code = "forbid"` with zero `#[allow(...)]` suppressions in production code.
- **In-memory caches only**: Workspace indexes and AST caches stay in process memory, and session rollback checkpoints stay in user-private temp storage without ever writing hidden files into user repositories.

### 2. Windows Shell & Diagnostics Engine (`agyrs` — Windows Only)

- **No filesystem sandbox**: Commands run with the full privileges of the Windows user account that started `agyrs.exe`. For read-only inspection/diagnostics sessions, start the server with `--read-only` (filters the selected surface to read-only tools).
- With `--profile code` or a selection that hides `exec`, `exec_batch` and `job_start`, an edit with inline verification is rejected before the first write. Preview requests can still show the proposed diff.
- **Client-side confirmation & MCP `2026-07-28` dual-era stdio**: All 7 shell tools declare complete 4-hint MCP `ToolAnnotations`, and whether an MCP tool call requires explicit user approval is controlled by your host MCP client (Antigravity). MCP `2026-07-28` clients (`server/discover`) never receive server-initiated `roots/list` requests and can pin a default directory via `--workspace <DIR>` or `AGYRS_SHELL_DEFAULT_CWD`. One-shot CLI runs (`agyrs exec --stdin-json`) execute directly in your terminal without client confirmation.
- **Child environment credential scrubbing**: Plugin installs enable `AGYRS_SHELL_SCRUB_ENV=1` by default so credential-shaped environment variables are scrubbed from child processes while local toolchains (`git`, `cargo`, `npm`, etc.) keep working. Use `AGYRS_SHELL_PRESERVE_ENV` (or `scripts/sync-plugin.ps1 -PreserveEnv <csv>`) to allowlist specific variable names, or pass `-ScrubEnv:$false` to opt out. High-risk remote/irreversible commands (such as `git push` or global config mutations) should be routed to the host's built-in command runner so host-side command approval applies.
- **Audit redaction**: Rotating JSONL audit logs (`%LOCALAPPDATA%\agyrs-shell\audit.jsonl`, 5 MiB rotation) and diagnostic command previews automatically redact PEM private keys, known token prefixes, JWTs, Bearer/Basic headers, URL credentials, and credential-shaped assignments, and omit raw Python inline source.
- **Process & handle isolation**: Windows child processes are launched via `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (preventing MCP stdio handle leakage), per-command `Job Object` boundaries, and a server-level `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` safeguard. `unsafe` Rust is strictly confined to `crates/agyrs-win32/src/win32/` with RAII handle wrappers and enforced by workspace `unsafe_code = "forbid"` (`#![deny(unsafe_code)]` in `crates/agyrs-win32/src/lib.rs`) + automated `crates/agyrs-shell/tests/architecture.rs` elsewhere.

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
