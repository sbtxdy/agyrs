<div align="center">

<img src="plugin/assets/logo.svg" alt="agyrs logo" width="72" />

# agyrs

**Search, edit and test code with an AI coding agent on Windows**

[![CI](https://img.shields.io/github/actions/workflow/status/sbtxdy/agyrs/ci.yml?branch=main&label=CI&style=flat-square)](https://github.com/sbtxdy/agyrs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/sbtxdy/agyrs?style=flat-square)](https://github.com/sbtxdy/agyrs/releases)
[![MIT](https://img.shields.io/badge/license-MIT-22C55E?style=flat-square)](LICENSE)

**English** · [简体中文](README.zh-CN.md) · [Quick start](#quick-start) · [Walkthrough](#walkthrough) · [Configuration](docs/configuration.md) · [Changelog](CHANGELOG.md)

</div>

`agyrs.exe` is a Rust [MCP](https://modelcontextprotocol.io/) server and command-line tool.
Use it in Codex, Antigravity or another MCP client to find callers, preview a multi-file change and check the result.
Static analysis is built in. Semantic tools start local language servers on demand.

## Quick start

1. Download and extract the `windows-x86_64` ZIP from [Releases](https://github.com/sbtxdy/agyrs/releases). No Rust installation is needed.
2. Open PowerShell 7 in the extracted folder. If installing both plugins, first install Node.js 20+ and the Codex CLI.
3. Choose **one** command below. Use the README bundled with your version if it differs from this checkout.

> [!WARNING]
> Before upgrading, back up personal files outside the plugin directories.
> The Antigravity installer removes extra rules, skills and assets. [Check what it replaces](#upgrades).

```powershell
# Both hosts
pwsh -File scripts/sync-plugin.ps1
```

```powershell
# Antigravity only
pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity
```

```powershell
# Codex only
pwsh -File scripts/sync-plugin.ps1 -HostTarget Codex
```

| Host | Setup and checks |
| --- | --- |
| Codex | Requires the Codex CLI. Open a new session and review hook permissions in `/hooks`. |
| Antigravity | Enable `agyrs` under **Customizations → Installed** and start a new session. Add `-SkipShell` at install time for code tools only. |
| Both | The default command verifies both installations and compares the two engine hashes. |

To check an existing installation without updating it, repeat the selected command with `-Verify`.
Full Antigravity verification requires Node.js. The Antigravity-only install runs a shorter smoke test.

**First request to your agent**

> Use agyrs to find where this project handles configuration errors. Show the definition, two callers and the most relevant test. Leave files unchanged.

### Build from source

Install Git, Rust 1.96+, the MSVC C++ build tools for x64 and the Windows SDK. The default source checks also use Node.js 20+. For the full L3 + E2E suite, use Node.js 26 as in CI. [Preverification](docs/configuration.md#preverification) uses `--permission` and `--test-isolation=none`.

```powershell
git clone https://github.com/sbtxdy/agyrs.git
cd agyrs
cargo build --locked --release -p agyrs-app
```

This builds `target/release/agyrs.exe` for standalone use. To install directly from source, run the selected sync command in the checkout instead of the build step.
To reuse an existing build, add `-BinaryPath target/release/agyrs.exe`.

### Other MCP clients

Point your client at the executable and a project directory. Replace both paths in this read-only example.

```json
{
  "mcpServers": {
    "agyrs": {
      "command": "C:/tools/agyrs/agyrs.exe",
      "args": ["mcp", "--workspace", "D:/work/project", "--profile", "code", "--read-only"]
    }
  }
}
```

Removing `--read-only` allows edits. Switch to `code+verify` to compare recorded checks with `verify_delta`.
Both profiles disable command execution, including formatting and inline verification. See [permissions and storage](SECURITY.md) before enabling execution.

## Walkthrough

The examples assume `agyrs.exe` is on `PATH`. You can also use the absolute path.
Check the available tools, grammars and host defaults in the binary you installed.

```powershell
agyrs schema --manifest
agyrs schema batch_search --pretty
agyrs schema --host codex mcp__agyrs__inspect
agyrs doctor --json
```

### Follow a change through the code

From the agyrs source root, find the code that invalidates cached paths and see what else depends on it.

```powershell
agyrs search --mode totals invalidate_paths -p crates/agyrs-core
agyrs analyze task_context --symbol WorkspaceEngine::invalidate_paths --def-file crates/agyrs-core/src/workspace/mod.rs
agyrs read crates/agyrs-core/src/workspace/mod.rs::WorkspaceEngine::invalidate_paths~1
agyrs affected-tests crates/agyrs-core/src/workspace/mod.rs
```

The method calls `update_mutated_paths`. The impact report separates direct callers from other paths that share this helper.
Review suggested checks before running them. Static references can miss dynamic calls.

### Preview and apply an edit

The `~1` in the read command includes one line of context on each side. Preview an edit to the comment above the method.

```powershell
agyrs apply --path crates/agyrs-core/src/workspace/mod.rs --target "already-warm indexes" --replacement "cached indexes" --dry-run --show-diff
```

The preview should show one replacement and zero modified files. To preview edits from a JSON file, use `agyrs apply --json-file patch.json --dry-run --show-diff`.

For a real change over MCP, stay in the same session and pass the absolute workspace `cwd` wherever supported.

1. Use `checkpoint` to mark a baseline before editing. Use the source `rev` from a complete search body or `read_slices` as `expected_rev`. Reserve `view_rev` for comparing reports.
2. Preview `apply_edits` with `dry_run:true`, `show_diff:true` and `strict_rev:true`. For supported code, use `syntax_check:"strict"` to block new syntax errors.
3. Review the diff. To apply it, send `plan_id` with the same edits and options, omitting `dry_run`. If the source changed, read it again and preview a fresh plan. For a trusted Node test, use [preverify and candidate_id](docs/configuration.md#preverification) to check both copies before writing. Use a workspace root with ordinary files. Linked Git worktrees and submodules with a `.git` file are unsupported.
4. Inspect `write`, `verify` and `rollback` separately. Inline verification runs after writing. For synchronous checks, set `rollback_on_verify_fail:true` to request rollback on failure.
5. Use `changes` to review the result. To undo, preview `checkpoint` rollback and confirm with the returned `plan_rev`. A label undoes transactions after that mark. `last` undoes the most recent transaction.

### Check a fix

In the source checkout, run this focused check before and after a change. Keep the same workspace, session and private data directory.

```powershell
agyrs verify --record --session-id dev -- cargo test -p agyrs-core invalidate_paths
```

After the second run, use `agyrs verify-delta --session-id dev --json`. Check `verify` for the command outcome and `tests` for test execution. `complete` describes the coverage of the comparison. `tests:"zero"` means no tests ran.

## Tool reference

Codex and Antigravity mark `batch_search`, `apply_edits`, `read_slices` and `exec` for preloading by default. Antigravity also preloads `quick_outline`. Other enabled tools are available on demand.

- In `batch_search`, group known functions in `text` or `regex` queries with `queries[].definition_body:true` for prioritized bodies and source revisions. At zero context, `enclosing_role:"def"` (up to four definitions) or `enclosing:true` (one definition for a bare name or `fn NAME`) can include short bodies automatically. These previews need a complete result, matching revision and space for all 2–16 lines (up to 512 UTF-8 bytes). Set `definition_body:false` to skip them. When space permits, a short Rust method forwarding to `self` can include a unique candidate signature from the same `impl`, shown once per batch. For a few same-named Rust methods and their references, `enclosing:true` can also show nearby `impl` or receiver declarations as `[scope L…]` with file revisions. Verify ambiguous bindings separately.
- Search groups missing requested bodies into `read_slices` requests by encoding. Fill known gaps in one call per workspace and encoding. Use `symbols` per file and one slice per range, up to 30 selectors after expansion. Keep required post-edit checks.
- For paginated source, a single path without selectors gets a shorter first MCP page (4 KiB by default, 2,560 bytes with expanded reads such as Codex adaptive). Files that fit still come back in full. Try top-level `preview_lines: 80` for an unknown location. In a large search batch, `[spill Q2 L60-74]` locates the second query on lines 60–74 of the saved result.

For an unfamiliar project, start with `analyze` and `{"action":"task_context","query":"fix cache invalidation"}`. Omit `query` for a module map.

| Task | MCP tools |
| --- | --- |
| Locate code or read a range | `batch_search`, `quick_outline`, `read_slices` |
| Find callers, dependencies and affected tests | `analyze`, `inspect`, `trace` |
| Change code | `apply_edits`, `rename_symbol`, `code_actions` |
| Review, compare or undo | `changes`, `verify_delta`, `checkpoint` |
| Run commands and recover output | `exec`, `exec_batch`, `log_read` |
| Manage jobs on one connection | `job_start`, `job_wait`, `job_list`, `job_kill`, `log_read` |

Codex enables the job tools. Antigravity users can select them with [`-ShellTools`](plugin/README.md#antigravity-settings).
Without `job_wait`, MCP `exec` and `exec_batch` run synchronously with a 120-second timeout limit. Use Git Bash, PowerShell 7 or Python for scripts.
For a local program, pass `program` and `args` together and omit `command`, `shell` and `login`. To check Node.js from the CLI, use `agyrs exec --program node --arg --version`.

## Configuration

Set these options before starting the server. The [configuration reference](docs/configuration.md) explains host overrides, advanced settings and experiments.

| Setting | Effect |
| --- | --- |
| `AGYRS_LSP_DISABLE=1` | Keep language servers off. `rename_symbol` and `code_actions` require a server. |
| `AGYRS_INDEX_DISK_CACHE=0` | Disable disk index reuse. The default cache can contain source code. |
| `AGYRS_MAX_INLINE_BYTES` | Set the reply size limit in bytes. Keep it within the client's limit. |
| `AGYRS_SHELL_SCRUB_ENV=1` | Filter inherited variables. Codex sets this by default. Use `-ScrubEnv` for Antigravity. |

## Upgrades

By default, Antigravity installs to `~/.gemini/config/plugins/agyrs/`. The Codex marketplace defaults to `%LOCALAPPDATA%\agyrs\codex-marketplace`. To keep an existing marketplace elsewhere, pass its registered path with `-CodexDir`.
Use the same sync command with `-DryRun` to preview an upgrade. It lists top-level rule and skill removals but can omit nested files.
Antigravity normally preserves custom `rules/AGENTS.md` and `hooks.json`. See [file ownership and custom hooks](plugin/README.md#upgrade-and-file-ownership).

Run the selected command without `-DryRun` to upgrade. The installer renames the old executable before moving the verified replacement into place. Running MCP sessions keep using the old version. Wait for sync to finish before starting a new session.

## Troubleshooting

- **Busy port or file.** Run `agyrs port-listeners 8080 --json` or `agyrs file-locks "D:\work\project" --json` with your port or absolute path. These CLI checks leave processes running.
- **Tool missing.** Check the selected profile and [host setup](plugin/README.md). For Antigravity eager-loading errors, sync with `-HostTarget Antigravity -ToolLoading lazy` and start a new session.
- **Incomplete result.** Check `scan_complete` and `reasons`. Call `cursor.tool` with `cursor.arguments` in the same session and workspace. Restart the query on revision mismatch.
- **Missing text in Codex.** In Code Mode, use `text(r.structuredContent?.text ?? r.content)`. For long replies, call `store(key, r)` first and recover clipped spans with `load(key)`. Shell tools return JSON in `content`.
- **Short test log.** Pass `log_id` to `log_read` on the same connection to read retained output. Check `stdout_log_truncated` and `stderr_log_truncated` for gaps. Use `job_wait` for background commands. `status_known:false` leaves the outcome unknown.
- **Approval required.** On `HOST_APPROVAL_REQUIRED`, use the host's approval flow. Check edit receipts before retrying. For `effects: unknown`, inspect the files first.

**Shell commands run with your Windows account's privileges.** Command output, job logs and verification results can contain secrets even with environment filtering enabled.
Remove secrets before sharing logs. Keep the private `PLUGIN_DATA` directory outside the workspace. It stores checkpoints, indexes and large results.

[Search and analysis guide](skills/agyrs-code-intel/SKILL.md) · [Editing and shell guide](skills/agyrs-edit-shell/SKILL.md) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Design decisions](specs/NON_GOALS.md)

agyrs grew out of a Rust rewrite of [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast). Licensed under the [MIT License](LICENSE).
