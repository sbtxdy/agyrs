# agyrs Plugin Bundle

This directory holds the Antigravity plugin manifest (`plugin.json`), logo (`assets/logo.svg`), OS-specific tool routing rules (`rules/AGENTS.unix.md`, `rules/AGENTS.windows.md`, `rules/AGENTS.windows-code.md`), and path-independent config templates (`mcp_config.template.json`, `mcp_config.unix.template.json`, `hooks.template.json`).

## Installing the Plugin

Run the platform installer from the repository root to compile and install into `~/.gemini/config/plugins/agyrs/`:

- **Windows (PowerShell)** — builds and lock-safe hot-swaps `agyrs.exe` (`mcpServers.agyrs`), installs all 4 skills (`agyrs-recon`, `agyrs-atomic-refactor`, `agyrs-cli`, `agyrs-shell`) and `rules/AGENTS.md` (from `plugin/rules/AGENTS.windows.md`):
  ```powershell
  pwsh -File scripts/sync-plugin.ps1
  ```
  Optional flags: `-BinaryPath <exe>`, `-SkipShell` (code-only install), `-ShellTools <csv>` (subset of `exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill`; diagnostics run via `agyrs` CLI only), `-ShellEagerTools <csv|none>` (default `exec`), `-ShellBashPath <bash.exe>`, `-ScrubEnv` (enable `AGYRS_SHELL_SCRUB_ENV=1` credential scrubbing), `-PreserveEnv <csv>` (set `AGYRS_SHELL_PRESERVE_ENV` allowlist alongside `-ScrubEnv`), `-SkipChecks`, `-SkipSkills`, `-SkipRules`, `-ForceTemplates`, `-ForceRules`, `-NoReload` (skip signalling active `--hot-reload` supervisors), `-DryRun`, `-Verify`.

  Windows MCP registrations enable `--hot-reload` by default. To disable the persistent `--hot-reload` supervisor, set `"AGYRS_HOT_RELOAD": "0"` in `mcp_config.json` `env` (takes effect immediately even if `--hot-reload` is still in `args`, and re-running `sync-plugin.ps1` automatically strips `--hot-reload` from `args`; `-NoReload` only skips signalling active supervisors during that sync run). You can inspect or trigger a live swap manually with `agyrs reload --status` or `agyrs reload`.

- **macOS / Linux** — builds `agyrs-code` and atomically installs it as `bin/agyrs` (`mcpServers.code`), 3 cross-platform skills, and `rules/AGENTS.md` (from `plugin/rules/AGENTS.unix.md`):
  ```bash
  bash scripts/install-plugin.sh
  ```

Legacy Windows `code` and `shell` entries are migrated to `agyrs`, retaining tool filters and the Bash path. Existing unrelated MCP entries, `hooks.json`, and locally customized `rules/AGENTS.md` files are preserved on upgrades unless you pass `-ForceTemplates`/`-ForceRules` (PowerShell) or `--force-templates`/`--force-rules` (Bash).

## Attribution

`agyrs` evolved from a Rust rewrite of [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) (MIT License) merged with the native Windows Rust shell & diagnostics engine (`agyrs-shell`).
