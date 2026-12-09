# agyrs Plugin Bundle

This directory holds the Antigravity plugin manifest (`plugin.json`), logo (`assets/logo.svg`), Windows tool routing rules (`rules/AGENTS.windows.md`, `rules/AGENTS.windows-code.md`), and path-independent config templates (`mcp_config.template.json`, `hooks.template.json`).

## Installing the Plugin

Run the Windows installer from the repository root to compile and install into `~/.gemini/config/plugins/agyrs/`:

- **Windows (PowerShell)** — builds and lock-safe hot-swaps `agyrs.exe` (`mcpServers.agyrs`), installs all 4 skills (`agyrs-recon`, `agyrs-atomic-refactor`, `agyrs-cli`, `agyrs-shell`) and `rules/AGENTS.md` (from `plugin/rules/AGENTS.windows.md`):
  ```powershell
  pwsh -File scripts/sync-plugin.ps1
  ```
  Optional flags: `-PluginDir <dir>` (installation target, also used by `-Verify`), `-BinaryPath <exe>`, `-SkipShell` (code-only install), `-ShellTools <csv>` (subset of `exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill`; diagnostics run via `agyrs` CLI only), `-ShellEagerTools <csv|none>` (default `exec`), `-ToolLoading <eager|lazy>` (`lazy` removes the `tools` block and passes `--eager-tools none` for Antigravity ACP; `eager` restores eager preloading), `-ShellBashPath <bash.exe>`, `-ScrubEnv` / `-ScrubEnv:$false` (`AGYRS_SHELL_SCRUB_ENV=1` is enabled by default in plugin installs; pass `-ScrubEnv:$false` to opt out), `-PreserveEnv <csv>` (set `AGYRS_SHELL_PRESERVE_ENV` allowlist), `-SkipChecks`, `-SkipSkills`, `-SkipRules`, `-ForceTemplates`, `-ForceRules`, `-NoReload` (skip signalling active `--hot-reload` supervisors), `-DryRun` (preview changes under `mcpServers.agyrs` and the action for `rules/AGENTS.md`, with environment values redacted), `-Verify`.

  Windows MCP registrations enable `--hot-reload` by default. To disable the persistent `--hot-reload` supervisor, set `"AGYRS_HOT_RELOAD": "0"` in the `env` section of `mcp_config.json`. The next MCP process started by the host reads this setting and disables the supervisor even if `args` still contains `--hot-reload`. Running `sync-plugin.ps1` again removes that argument. `-NoReload` skips the reload signal for that sync run. You can inspect or trigger a live swap manually with `agyrs reload --status` or `agyrs reload`.

Existing unrelated MCP entries, `hooks.json`, and locally customized `rules/AGENTS.md` files are preserved on upgrades unless you pass `-ForceTemplates`/`-ForceRules`.
`hooks.template.json` enables `SessionStart` by default; `agyrs hook-post-tool` remains available if you opt to wire a manual `PostToolUse` cache-invalidation hook.

Run `agyrs doctor --json` from the installed bundle to compare `server.plugin_version` from the plugin manifest with `server.package_version` and `server.git_sha` from the running binary.

## Attribution

`agyrs` evolved from a Rust rewrite of [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) (MIT License) merged with the native Windows Rust shell & diagnostics engine (`agyrs-shell`).
