# agyrs Plugin Bundle

This directory holds the Antigravity plugin manifest (`plugin.json`), logo (`assets/logo.svg`), Windows routing rules for the [unified profile](rules/AGENTS.windows.md) and [code-only profile](rules/AGENTS.windows-code.md), and path-independent config templates (`mcp_config.template.json`, `hooks.template.json`).

## Antigravity defaults

- **15 default MCP tools** (plus optional `job_start`/`job_wait`/`job_list`/`job_kill` via `-ShellTools`):
  - **5 eager**: `batch_search`, `apply_edits`, `quick_outline`, `read_slices`, `exec`
  - **10 lazy** tools include `analyze` (static `task_context` and repository analysis, LSP `diagnostics`/`semantic_refs`), `inspect` (definition, type, implementations, callers, tests), `trace` (function paths), `verify_delta` (recorded results only, available in `all` and `code+verify`), `code_actions` (quick fix preview and CAS), `checkpoint` (unified session rollback), `changes` (read-only task evidence), `rename_symbol` (cross-file LSP + CAS edit), `exec_batch` (independent parallel commands), `log_read` (retained log paging)
- **Lazy LSP Proxy CLI (`AGYRS_LSP_DISABLE=1` to opt out)**: Auto-detects `rust-analyzer`, `typescript-language-server` / `tsgo` / TS 7 `tsc.exe --lsp`, `pyright` / `basedpyright`, `gopls`, and `clangd` on demand for `inspect`, `code_actions`, `trace(semantic: true)`, `agyrs diagnostics`, `agyrs semantic-refs`, `agyrs lsp`, and atomic `rename_symbol`. For C/C++, agyrs searches absolute local `PATH` entries outside the project for `clangd.exe` with `--enable-config=false`. Set `AGYRS_LSP_CPP_BIN` to a trusted absolute executable path to override discovery.
- The two skills are [`agyrs-code-intel`](../skills/agyrs-code-intel/SKILL.md) for snapshots, search, AST slices, `analyze` and LSP queries, and [`agyrs-edit-shell`](../skills/agyrs-edit-shell/SKILL.md) for atomic edits, `rename_symbol`, checkpoints, Windows shell commands and diagnostics.
- **4 lifecycle hooks** (`hooks.template.json`): `SessionStart` (`session-start`), `PreToolUse` (`hook-pre-tool` on `edit_file|write_file`), `PostToolUse` (`hook-post-tool` on `edit_file|write_file`), and `PreInvocation` (`hook-pre-invocation`).
- **Default Antigravity MCP `env`**: `AGYRS_MAX_INLINE_BYTES=10200`, `AGYRS_SHELL_COMPACT_DEFAULT=1`, `AGYRS_SHELL_STRUCTURED_CONTENT=0`, `AGYRS_SHELL_REQUIRE_CWD=0`, `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=10200`, and `AGYRS_SHELL_SCRUB_ENV=0` (opt in via `-ScrubEnv`). For client-specific defaults, omit both byte overrides. Neither host template masks command output; configure redaction in the host before sharing logs.

### Reviewing edits in Antigravity

The Desktop Review drawer tracks edits associated with a conversation. The IDE Source Control view shows the Git working tree and index. An [upstream report](https://github.com/INK-Q/agy-fast/issues/250) describes missing entries in Desktop after mixing native and MCP edits. We have not reproduced that issue with agyrs.

Use the native editor for ordinary edits at several locations in one file. Use `apply_edits` when you need a transaction, revision checks, strict syntax validation or inline verification. Respect the active permissions in both paths.

To check what changed, run these commands in the workspace that was edited.

```powershell
git status --short --untracked-files=all
git diff --
git diff --cached --
```

The first diff covers unstaged changes to tracked files. The second covers staged changes. Open each untracked file listed by `git status` to inspect its contents.

## Codex defaults

[Codex](../codex/mcp.json) starts `./bin/agyrs.exe` from the plugin root. It enables 19 MCP tools and marks `batch_search`, `apply_edits`, `read_slices` and `exec` eager. The other 15 tools, including `quick_outline` and all four `job_*` tools, are available on demand. It defaults to `AGYRS_OUTPUT_PROFILE=adaptive`, `AGYRS_SHELL_REQUIRE_CWD=1` and `AGYRS_SHELL_SCRUB_ENV=1`.

The [managed hooks](../codex/hooks.json) call `agyrs.exe hook-codex <Event>` from `$env:PLUGIN_ROOT\bin`. They handle `SessionStart`, `UserPromptSubmit`, and the `PreToolUse` and `PostToolUse` events for `apply_patch`.

## Maintaining skill guides

Edit `skills/*/SKILL.md`, not an installed copy. Keep selection criteria and recovery steps in the guide, parameter lists in the tool schema, and setup flags here. Tool sections start with a level-two heading whose first word is the backtick-quoted tool name. Within a section, put host-specific lines between standalone `<!-- agyrs:host=codex -->` (or `antigravity` / `generic`) and `<!-- agyrs:end -->` markers. Do not nest blocks or span sections. Shared lines need no markers. The renderer filters by both host and enabled tools; `schema --skills`, MCP prompts/resources and installers share the result.

After rebuilding, run `node scripts/prefix-budget.mjs --bin target/debug/agyrs.exe` from the repo root. It checks unified, code-only, read-only and filtered Antigravity registrations plus the full Codex profile. Turn-0 counts rendered plugin rules (none for Codex), rendered skill headers, initialization instructions, eager schemas and the stable snapshot. Project and user rules and on-demand bodies are excluded. Body growth over the per-profile baseline produces a warning. Use `--json` for `report.profiles` or `--static-only` to check source files without rendering.

## Installing the Plugin

Run the installer in PowerShell from the repository root or an extracted `windows-x86_64` release ZIP. The ZIP uses its bundled `agyrs.exe`. A source checkout builds once with Rust and MSVC for x64. The default source checks require Node.js even for a single host. Installing or verifying the Codex cache also requires the Codex CLI.

```powershell
# Install and verify both hosts, including an engine hash comparison
pwsh -File scripts/sync-plugin.ps1

# To install in just one host, choose one of these commands
# pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity
# pwsh -File scripts/sync-plugin.ps1 -HostTarget Codex

# To build the Codex marketplace only
# pwsh -File scripts/sync-plugin.ps1 -HostTarget Codex -InstallCodex:$false
```

| Target | Installation and verification |
| --- | --- |
| `All` (default) | Installs the plugin in both hosts, checks the Codex bundle and cache, compares engine hashes and runs the Antigravity verifier. Requires Node.js. |
| `Antigravity` | Installs under `~/.gemini/config/plugins/agyrs/` and smoke-tests the engine. Use `-Verify` for a separate full installation check with Node.js. |
| `Codex` | Updates the marketplace at `%LOCALAPPDATA%\agyrs\codex-marketplace` by default, installs the plugin and verifies the cache. Open a new Codex session to review hook trust in `/hooks`. |

Use `-PluginDir <dir>` for the Antigravity installation and `-CodexDir <dir>` for the dedicated marketplace. `-InstallCodex:$false` skips Codex cache installation and verification. `-SkipShell`, `-SkipSkills` or `-ReadPreviewLines` selects Antigravity when `-HostTarget` is omitted. Codex requires the full plugin.

### Antigravity settings

- `-SkipShell` selects the code-only profile and `AGENTS.windows-code.md`. Registrations that include shell tools or `verify_delta` use `AGENTS.windows.md`. Each routing bullet starts with the tool names it requires. Sync filters the bullets using the final enabled tools and `--read-only`. Hiding only `apply_edits` can still leave semantic writes, checkpoint rollback and commands enabled. Directory restrictions apply only to their configured paths.
- `-ReadPreviewLines 150` enables the optional preview for unbounded, numbered source reads. New installs default to off. Use `0` to disable it, `-DryRun` to preview or `-Verify` to check. A normal upgrade without the option preserves existing hooks. With this option, the installer refuses to overwrite custom hooks even with `-ForceTemplates`. To merge by hand, copy the top-level `agyrs-read-preview` group from [the template](hooks.read-preview.template.json) alongside `agyrs-invalidate` in `hooks.json`. Replace `__AGYRS_BIN_CMD__` with the same JSON-escaped executable path used by `agyrs-invalidate` and `__AGYRS_READ_PREVIEW_LINES__` with a positive line count. Remove just the preview group to disable it.
- `-ShellTools <csv>` replaces the shell tool list. To keep the defaults and enable all job tools, pass `-ShellTools 'exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill'`. Supply `stdin` once at launch. Selecting `job_start` alone leaves out `job_wait` and `job_kill`, which you need to wait for or stop the child. Use `-ShellEagerTools <csv|none>` to change the default eager selection of `exec`. Windows host diagnostics run through the CLI.
- `exec_batch` runs independent commands with a concurrency limit and optional `fail_fast`. Shell variables `$OUT_*` and `$FILE_*` receive no batch data. Use separate calls for dependent steps. For background services, supply `ready.port`. See the [v6 migration notes](../docs/configuration.md#experiments-and-migration--实验与迁移) for retired fields and replacements.
- For ACP eager-loading errors, check the path reported by `agyrs doctor --json`. The default Desktop configuration tells you nothing about a separate ACP copy. Confirm which plugin ACP uses before running `pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity -ToolLoading lazy`. For a separate installation append its directory, for example `-PluginDir 'D:\ACP Tools\O''Neil\agyrs'`. This removes the `tools` block and passes `--eager-tools none`. Review custom per-tool settings first. Use `-ToolLoading eager` to restore preloading.
- `-ShellBashPath <bash.exe>` selects Git Bash. `-ScrubEnv` filters inherited variables and `-PreserveEnv <csv>` adds exceptions while filtering is active. `ANTIGRAVITY_*` stays excluded. Use `-ScrubEnv:$false` to restore the default.

### Upgrade and file ownership

Use `-DryRun` to preview installation targets, Antigravity configuration changes and stale rules and skills. The preview redacts environment values. Supply `-BinaryPath <exe>` for a full tool-selection preview when the source tree has no release build. `-SkipChecks` skips source quality checks.

Keep personal rules and skills outside the agyrs installation. The installer records the exact managed rule bytes in `.rules-sha256`. It upgrades unmodified defaults, preserves customized `rules/AGENTS.md` with its previous baseline and removes other visible entries under `rules/`. Review custom routing after changing tools. `-SkipRules` leaves rules and the baseline untouched. `-ForceRules` replaces customized routing with the current rendered default. The installer removes skill directories outside the active selection and mirrors files inside managed skills and `assets/`. Mirroring also removes extra files. `-SkipSkills` skips skill updates.

The installer preserves unrelated Antigravity MCP entries and custom hooks in the Antigravity installation and Codex marketplace. `-ForceTemplates` rebuilds the Antigravity registration and replaces hooks for the selected hosts. Codex generates its MCP registration from [codex/mcp.json](../codex/mcp.json) on each sync. Edit the source template to change fixed `env` values such as `AGYRS_SHELL_STRUCTURED_CONTENT`. Settings in `env_vars` can be supplied before starting Codex.

### Recovering from a failed sync

Each local installation commits separately. If a managed file update or local check fails, the installer restores the previous files in reverse order. It leaves later edits in place. If you see `Cannot restore`, close any program locking the affected file and compare it with the reported backup before retrying. Keep the backup until you have reconciled your changes. Power loss and forced termination can interrupt recovery.

With `-HostTarget All`, Antigravity commits first. The Codex marketplace commits before CLI registration and cache installation. A CLI failure leaves the verified local package in place. Retry the failed host with `-HostTarget Codex` or `-HostTarget Antigravity`, reusing the same paths and options, then run `-Verify`. Running MCP processes keep their original engine. After they exit, a later successful sync can clean up retained images.

### Verify an existing installation

`-Verify` checks the selected installations without updating them. From an extracted ZIP, it compares the installed engine with the bundled `agyrs.exe` unless you specify another file. Use `-BinaryPath <exe>` to reuse an existing engine for installation or require an exact SHA-256 match during verification. Relative binary paths resolve from the caller's directory.

Custom Codex hooks are compared separately. A missing or different cached hook produces a warning. Review both copies before reinstalling to preserve local edits.

For Antigravity alone, `node scripts/verify-install.mjs --binary-path <exe>` checks the installed engine against a specific file, including from a ZIP. In a source checkout, `--check-source` also checks managed files and reports Git revision drift. Without an explicit binary, it compares the local `release/agyrs.exe` if present under `CARGO_TARGET_DIR` (default `target`, relative to the repository root). Leave `CARGO_BUILD_TARGET` unset for the default layout. Setting it to `x86_64-pc-windows-msvc` adds that subdirectory before `release`. `--strict-source` makes Git revision and local build hash differences fail verification.

### Upgrades

Plugin synchronization stages the new engine in the installation directory and verifies its SHA-256. It renames the old executable, moves the staged file into place and attempts to restore the old version if the final move fails. A running MCP process continues to serve until it exits. Start new sessions after synchronization finishes.

Sync removes retired hot-reload settings and drops `job_write` and `repo_map` from mixed tool lists. If removing obsolete entries would leave the Antigravity `--tools` list empty, a default sync stops and preserves the registration. Select [supported replacements](../docs/configuration.md#experiments-and-migration--实验与迁移) in `mcp_config.json` before retrying.

There is no in-process worker handoff or `agyrs reload` command. Use `-DryRun` to inspect the planned replacement and configuration migration, then start a new host session after installation.

Run `.\bin\agyrs.exe doctor --json` to inspect `server.plugin_version`, `server.package_version` and `server.git_sha`. The Codex manifest uses a generated version with a content fingerprint, so its version can differ from the engine's package version.

## Attribution

`agyrs` evolved from a Rust rewrite of [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) (MIT License) merged with the native Windows Rust shell & diagnostics engine (`agyrs-shell`).
