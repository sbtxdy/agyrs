# Security Policy

## Security Model & Trust Boundary

`agyrs` is Windows-only. Its code and shell engines share one native Rust executable. The enabled tools and workspace policies determine which operations a client can request.

### 1. Code Engine (`agyrs` — Windows)

- **Default workspace write confinement & read-only directories**: `apply_edits` blocks writes, renames, deletions, and `verify_cwd` escapes outside workspace `cwd` and authorized writable roots (including `../`, out-of-bounds absolute paths, and symlink escapes) at stage 0 with `[effects: none]`. Cross-workspace writes and `verify_cwd` require explicit opt-in via repeatable `--writable-dir <DIR>`, `AGYRS_WRITABLE_DIRS`, multi-root host workspace siblings, or `AGYRS_ALLOW_OUTSIDE_CWD=1` (with `--read-only-dir` / `AGYRS_READ_ONLY_DIRS` always taking precedence). All workspace, `.git`, and read-only boundaries are re-verified while holding transaction and file locks immediately before disk commit to block plan-to-commit TOCTOU symlink swaps; for built-in `edit_file|write_file`, `PreToolUse` (`hook-pre-tool`) enforces the same workspace `.git` and read-only directory policies.
- **Hardened read-only Git execution**: `batch_search` (`type: "git"`), `agyrs diff-impact`, and `snapshot` reject mutating Git subcommands and hostile flags (`--ext-diff`, `--textconv`, `-c`, etc.), inject `--no-ext-diff` / `--no-textconv` and `GIT_LFS_SKIP_SMUDGE=1`, and pass environment-level `GIT_CONFIG_COUNT` overrides plus a zero-subprocess scan of repository `.git/config` (and `config.worktree` / `[include]`) to neutralize arbitrary execution sinks (`core.fsmonitor`, `core.sshCommand`, `core.hooksPath`, `diff.external`, `diff.*.textconv`, `filter.*.smudge/clean/process`, `credential.helper`, `gpg.program`, etc.) in untrusted repositories.
- **MCP permissions.** All 19 registered tools (15 enabled by default and 4 opt-in `job_*` tools) publish `readOnlyHint`, `destructiveHint`, `idempotentHint` and `openWorldHint`. Disabling command execution sets `openWorldHint` to false for `apply_edits` and `rename_symbol`. `--read-only` restricts tools, instructions, skill prompts and resources to read-only operations.
- **Startup settings.** Invalid nonblank values for the MCP server's Boolean switches prevent startup. The separate SessionStart hook treats an invalid `AGYRS_STABLE_PREFIX_ONLY` as unset. MCP `2026-07-28` (`server/discover` and `_meta["io.modelcontextprotocol/protocolVersion"]`) operates statelessly with `--workspace <DIR>` or `AGYRS_WORKSPACE` and sends no server-initiated `roots/list` requests.
- `--profile code+verify` adds read-only comparison. `changes` and `verify_delta` compare existing evidence. `complete` describes coverage. Check `verify` and `tests` separately. Authorized `verify --record`, `exec` and synchronous inline checks with `verify_record:true` can retain fingerprints, counts and up to five sanitized `error_labels` in private session storage. `flaky` flags differing outcomes or error sets for the same command and source. Session IDs select history.
- **Rust safety**. Code-engine crates inherit `unsafe_code = "forbid"`. `scripts/hygiene/rust.mjs` enforces workspace dependency boundaries, confines `unsafe` to `crates/agyrs-win32/src/win32/` and restricts console switching to `console_break.rs`. `crates/agyrs-shell/tests/architecture.rs` checks the seven-tier shell DAG and production line limits.
- **Local language servers**. `analyze` action `lsp_status` reads a snapshot without starting servers. For C/C++, a nonempty `AGYRS_LSP_CPP_BIN` must point to a trusted absolute executable. Otherwise discovery accepts `clangd.exe` from absolute local `PATH` entries outside the project and checks the resolved target as well. Defaults include `--enable-config=false` and `--background-index=false`. `AGYRS_LSP_DISABLE=1` disables LSP startup.
- **Private storage outside the workspace.** The code engine keeps checkpoints, verification history, large query results and hook state under `PLUGIN_DATA`. It uses `AGYRS_PLUGIN_DATA`, then `PLUGIN_DATA`, then `%LOCALAPPDATA%\agyrs\data`. It does not create a hidden `.agyrs` directory in the repository.
- **Private disk index.** V2 snapshots in `PLUGIN_DATA/index-cache` can contain source text, paths, fingerprints and encoding metadata. The engine rebuilds trigrams from text in memory. V2 omits the symbol index. Separate single-root call graph snapshots can contain function names, imports and call edges. Review both when planning cleanup. Set `AGYRS_INDEX_DISK_CACHE=0` to disable both caches.

### 2. Windows Shell & Diagnostics Engine (`agyrs` — Windows Only)

- **No filesystem sandbox**: Commands run with the full privileges of the Windows user account that started `agyrs.exe`. For read-only inspection/diagnostics sessions, start the server with `--read-only` (filters the selected surface to read-only tools).
- `code`, `code+verify` and tool selections without `exec`, `exec_batch` or `job_start` disable command execution. A plain `dry_run` can show proposed edits. Formatted previews (`preview_format:true`), pre-commit formatting including AST rewrites, and commits requesting inline `verify` require execution permission. Permission failures occur before writing (`[effects: none]`).
- [Preverification](docs/configuration.md#preverification) executes code even with `dry_run:true`. Both `preverify` and `candidate_id` require write and execution access. Use only trusted tests, dependencies, proposed code and external tools. The server runs the unchanged test on separate private copies of the original and proposed inputs. Node's permission model limits access but cannot safely contain hostile code. The results cover only the declared inputs and tests run.
- Treat `candidate_id` as a single-use credential. Review the diff and both test summaries before submitting it to the same server, workspace and session within five minutes. The server rechecks the inputs and Node identity before writing the tested bytes without rerunning the test or formatter. Request a fresh preview if the inputs change or the credential expires.
- A resident `apply_edits` preview may cache the original edits for up to five minutes. `plan_id` replay rechecks the workspace, session, path policy, source and final bytes. A commit may add `auto_mark:true` or an allowlisted read-only check if the preview omitted verification. A previewed command stays bound. All checks require execution permission and use the `exec` command policy.
- **Job input** is supplied once through `job_start` or `exec` and is never writable after launch. Calling the retired `job_write` tool returns a migration hint. `job_start` rejects `interactive` as an unknown field. Treat every supplied input as data a child can echo, persist or interpret. Keep secrets out of stdin and review output before sharing. The server omits input bodies from receipts and audit records.
- **Client-side confirmation & MCP `2026-07-28` dual-era stdio**: All 7 shell tools (3 enabled by default in the unified profile + 4 opt-in `job_*`) declare complete 4-hint MCP `ToolAnnotations`, and whether an MCP tool call requires explicit user approval is controlled by your host MCP client. MCP `2026-07-28` clients (`server/discover`) never receive server-initiated `roots/list` requests and can pin a default directory via `--workspace <DIR>` or `AGYRS_SHELL_DEFAULT_CWD`. One-shot CLI runs (`agyrs exec --stdin-json`) execute directly in your terminal without client confirmation.
- **Command output**: agyrs does not mask credentials in stdout, stderr, summaries, job logs or verification results. Treat these as sensitive, avoid printing secrets and configure redaction in the host before sharing them. A model proxy may not cover local logs or standalone CLI use.
- **Shell storage.** Shell output spills and temporary command scripts use the `agyrs-shell` subdirectory of the system temporary directory. Changing `AGYRS_PLUGIN_DATA` leaves these files and the audit log in their separate locations.
- **Child environment & `HOST_APPROVAL_REQUIRED` gate**: The CLI and Antigravity default to `AGYRS_SHELL_SCRUB_ENV=0`. Pass `scripts/sync-plugin.ps1 -ScrubEnv` for Antigravity (optionally paired with `-PreserveEnv <csv>` / `AGYRS_SHELL_PRESERVE_ENV`) to scrub credential-shaped environment variables from child processes. This does not filter output. High-risk remote/irreversible commands (such as `git push`, `git reset --hard`, force deletes, or protected/global config mutations) and `ANTIGRAVITY_*` host-token commands are intercepted natively by the built-in `HOST_APPROVAL_REQUIRED` gate and handed off to the host for confirmation.
- **Audit redaction.** Shell audit logs rotate at 5 MiB in `%LOCALAPPDATA%\agyrs-shell\audit.jsonl`. If `LOCALAPPDATA` is missing or empty, the log uses `agyrs-shell\audit.jsonl` under the system temporary directory. Audit records and diagnostic command previews automatically redact PEM private keys, known token prefixes, JWTs, Bearer/Basic headers, URL credentials and credential-shaped assignments, and omit raw Python inline source.
- **Process & handle isolation**: Windows child processes are launched via `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (preventing MCP stdio handle leakage), per-command `Job Object` boundaries, and a server-level `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` safeguard. The Win32 crate uses `#![deny(unsafe_code)]` with narrowly scoped FFI and RAII handle wrappers.

The Shell environment builder always excludes `ANTIGRAVITY_*`, regardless of the scrub and preserve settings. A truncated pre-edit Hook checks the recovered path or rejects the request if no target can be established.

## Supported Versions

| Version | Supported |
| :--- | :---: |
| `6.x` | Yes |
| `< 6.0.0` | No |

## Reporting a Vulnerability

If you discover a security vulnerability (for example: workspace boundary escape, read-only Git bypass, audit redaction bypass, Win32 handle/process-tree escape, or protocol DoS), **please do not open a public issue with exploit details**.

Instead, report it privately via GitHub Security Advisories:

- Open the **Security** tab of `https://github.com/sbtxdy/agyrs` and click **Report a vulnerability**.

Please include:

1. A clear description of the issue and affected component (`agyrs` code engine, shell/diagnostics engine, CLI, or plugin installer).
2. Minimal reproduction steps (OS version, runtime/subcommand, and invocation arguments).
3. Impact assessment and, if known, a suggested mitigation.

We aim to acknowledge reports within 72 hours and coordinate a fix before public disclosure.
