# agyrs Plugin Bundle

This directory holds the Antigravity plugin manifest (`plugin.json`), logo (`assets/logo.svg`), exception-driven Windows tool routing rules (`rules/AGENTS.windows.md`, `rules/AGENTS.windows-code.md`), and path-independent config templates (`mcp_config.template.json`, `hooks.template.json`).

## Default Surface

- **10 default MCP tools** (plus 7 zero-token `visibility: ["app"]` MCP App tools `ui_*`, and optional `job_start`/`job_wait`/`job_list`/`job_kill` via `-ShellTools`):
  - **5 eager**: `batch_search`, `apply_edits`, `quick_outline`, `read_slices`, `exec`
  - **5 lazy**: `analyze` (6 static intelligence actions), `checkpoint` (unified session rollback), `rename_symbol` (cross-file LSP + CAS edit), `exec_batch` (DAG runner), `log_read` (retained log paging)
- **Embedded MCP Apps (`ui://agyrs/*`, opt out via `AGYRS_MCP_APPS=0`)**: Antigravity `aux_pane` workbench (`ui://agyrs/workbench` for checkpoint time-travel diff/rollback, interactive `dep_graph`/`diff_impact` source jumps & context pills, and index/LSP controls) plus collapsible inline preview cards (`ui://agyrs/inline-card`) for `apply_edits` and `analyze`.
- **Lazy LSP Proxy CLI (`AGYRS_LSP_DISABLE=1` to opt out)**: Auto-detects `rust-analyzer`, `typescript-language-server` / TS 7 `tsc.exe --lsp`, `pyright` / `basedpyright`, and `gopls` on demand for `agyrs diagnostics`, `agyrs semantic-refs`, `agyrs lsp`, and atomic `rename_symbol`.
- **2 consolidated skills**: `agyrs-code-intel` (snapshot, search, AST slicing, `analyze`, read-only & LSP CLI) and `agyrs-edit-shell` (atomic edits, `rename_symbol`, checkpoints, MCP Apps, Windows shell, diagnostics CLI).
- **4 lifecycle hooks** (`hooks.template.json`): `SessionStart` (`session-start`), `PreToolUse` (`hook-pre-tool` on `edit_file|write_file`), `PostToolUse` (`hook-post-tool` on `edit_file|write_file`), and `PreInvocation` (`hook-pre-invocation`).
- **Default MCP `env`**: `AGYRS_MAX_INLINE_BYTES=9800`, `AGYRS_SHELL_COMPACT_DEFAULT=1`, `AGYRS_SHELL_STRUCTURED_CONTENT=0`, `AGYRS_SHELL_REQUIRE_CWD=0`, `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=9216`, `AGYRS_SHELL_SCRUB_ENV=0` (opt in via `-ScrubEnv`), and `AGYRS_SHELL_REDACT_OUTPUT=1`.

## Installing the Plugin

Run the Windows installer from the repository root to compile and install into `~/.gemini/config/plugins/agyrs/`:

- **Windows (PowerShell)** — builds and lock-safe hot-swaps `agyrs.exe` (`mcpServers.agyrs`), installs both consolidated skills (`agyrs-code-intel`, `agyrs-edit-shell`), all 4 lifecycle hooks, and `rules/AGENTS.md` (from `plugin/rules/AGENTS.windows.md`):
  ```powershell
  pwsh -File scripts/sync-plugin.ps1
  ```
  Optional flags: `-PluginDir <dir>` (installation target, also used by `-Verify`), `-BinaryPath <exe>`, `-SkipShell` (code-only install using `AGENTS.windows-code.md`), `-ShellTools <csv>` (subset of `exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill`; diagnostics run via `agyrs` CLI only), `-ShellEagerTools <csv|none>` (default `exec`), `-ToolLoading <eager|lazy>` (`lazy` removes the `tools` block and passes `--eager-tools none` for Antigravity ACP; `eager` restores eager preloading), `-ShellBashPath <bash.exe>`, `-ScrubEnv` / `-ScrubEnv:$false` (`AGYRS_SHELL_SCRUB_ENV=0` is the default to preserve toolchains; pass `-ScrubEnv` to opt in), `-PreserveEnv <csv>` (set `AGYRS_SHELL_PRESERVE_ENV` allowlist), `-SkipChecks`, `-SkipSkills`, `-SkipRules`, `-ForceTemplates`, `-ForceRules`, `-NoReload` (skip signalling active `--hot-reload` supervisors), `-DryRun` (preview changes under `mcpServers.agyrs` and `rules/AGENTS.md`, with environment values redacted), `-Verify`.

  Windows MCP registrations enable `--hot-reload` by default. To disable the persistent `--hot-reload` supervisor, set `"AGYRS_HOT_RELOAD": "0"` in `env` of `mcp_config.json`. You can inspect or trigger a live swap manually with `agyrs reload --status` or `agyrs reload`.

Existing unrelated MCP entries, customized `hooks.json`, and locally customized `rules/AGENTS.md` files are preserved on upgrades unless you pass `-ForceTemplates`/`-ForceRules`.

Run `agyrs doctor --json` from the installed bundle to compare `server.plugin_version` from the plugin manifest with `server.package_version` and `server.git_sha` from the running binary.

## Attribution

`agyrs` evolved from a Rust rewrite of [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) (MIT License) merged with the native Windows Rust shell & diagnostics engine (`agyrs-shell`).
