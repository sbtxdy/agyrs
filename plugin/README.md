# agyrs Plugin Bundle

This directory holds the Antigravity plugin manifest (`plugin.json`), logo (`assets/logo.svg`), exception-driven Windows tool routing rules (`rules/AGENTS.windows.md`, `rules/AGENTS.windows-code.md`), and path-independent config templates (`mcp_config.template.json`, `hooks.template.json`).

## Default Surface

- **15 default MCP tools** (plus optional `job_start`/`job_wait`/`job_list`/`job_kill` via `-ShellTools`):
  - **5 eager**: `batch_search`, `apply_edits`, `quick_outline`, `read_slices`, `exec`
  - **10 lazy** tools include `analyze` (static `task_context` and repository analysis, LSP `diagnostics`/`semantic_refs`), `inspect` (definition, type, implementations, callers, tests), `trace` (function paths), `verify_delta` (recorded results only, available in `all` and `code+verify`), `code_actions` (quick fix preview and CAS), `checkpoint` (unified session rollback), `changes` (read-only task evidence), `rename_symbol` (cross-file LSP + CAS edit), `exec_batch` (DAG runner), `log_read` (retained log paging)
- **Lazy LSP Proxy CLI (`AGYRS_LSP_DISABLE=1` to opt out)**: Auto-detects `rust-analyzer`, `typescript-language-server` / `tsgo` / TS 7 `tsc.exe --lsp`, `pyright` / `basedpyright`, `gopls`, and `clangd` on demand for `inspect`, `code_actions`, `trace(semantic: true)`, `agyrs diagnostics`, `agyrs semantic-refs`, `agyrs lsp`, and atomic `rename_symbol`. For C/C++, agyrs searches absolute local `PATH` entries outside the project for `clangd.exe` with `--enable-config=false`. Set `AGYRS_LSP_CPP_BIN` to a trusted absolute executable path to override discovery.
- **2 consolidated skills**: `agyrs-code-intel` (snapshot, search, AST slicing, `analyze`, read-only & LSP CLI) and `agyrs-edit-shell` (atomic edits, `rename_symbol`, checkpoints, Windows shell, diagnostics CLI).
- **4 lifecycle hooks** (`hooks.template.json`): `SessionStart` (`session-start`), `PreToolUse` (`hook-pre-tool` on `edit_file|write_file`), `PostToolUse` (`hook-post-tool` on `edit_file|write_file`), and `PreInvocation` (`hook-pre-invocation`).
- **Default Antigravity MCP `env`**: `AGYRS_MAX_INLINE_BYTES=10200`, `AGYRS_SHELL_COMPACT_DEFAULT=1`, `AGYRS_SHELL_STRUCTURED_CONTENT=0`, `AGYRS_SHELL_REQUIRE_CWD=0`, `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=10200`, and `AGYRS_SHELL_SCRUB_ENV=0` (opt in via `-ScrubEnv`). For client-specific defaults, omit both byte overrides. Neither host template masks command output; configure redaction in the host before sharing logs.

## Maintaining skill guides

Edit `skills/*/SKILL.md`, not an installed copy. Keep selection criteria and recovery steps in the guide, parameter lists in the tool schema, and setup flags here. Tool sections start with a level-two heading whose first word is the backtick-quoted tool name. Within a section, put host-specific lines between standalone `<!-- agyrs:host=codex -->` (or `antigravity` / `generic`) and `<!-- agyrs:end -->` markers. Do not nest blocks or span sections. Shared lines need no markers. The renderer filters by both host and enabled tools; `schema --skills`, MCP prompts/resources and installers share the result.

After rebuilding, run `node scripts/prefix-budget.mjs --bin target/debug/agyrs.exe` from the repo root. It checks the Antigravity unified and code-only profiles plus the full Codex profile. Turn-0 counts the plugin rule template (none for Codex), rendered skill headers, initialization instructions, eager schemas and stable snapshot, not project/user rules or on-demand bodies. Body growth over the per-profile baseline warns without raising the budget or failing the check. `--json` exposes `report.profiles`; `--static-only` checks source files without rendering.

## Installing the Plugin

Run the Windows installer from the repository root (or an extracted Release ZIP) to build once, install, and verify both Antigravity (`~/.gemini/config/plugins/agyrs/`) and Codex (`agyrs-codex` marketplace + installed plugin cache) by default. The dual-host installer requires Node.js and the Codex CLI. Codex starts `./bin/agyrs.exe` from the plugin root for MCP. Its PowerShell session invokes `agyrs.exe hook-codex <Event>` from `$env:PLUGIN_ROOT\bin` for each managed hook.

- **Windows (PowerShell)** — builds and lock-safe hot-swaps `agyrs.exe` (`mcpServers.agyrs`), installs both consolidated skills (`agyrs-code-intel`, `agyrs-edit-shell`), all 4 lifecycle hooks, and `rules/AGENTS.md` (from `plugin/rules/AGENTS.windows.md`), and syncs/verifies Codex unless scoped via `-HostTarget`:
  ```powershell
  # Default: Antigravity + Codex (requires Node.js + Codex CLI)
  pwsh -File scripts/sync-plugin.ps1

  # Antigravity only (no Codex CLI required)
  pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity
  ```
  Optional flags: `-HostTarget <All|Antigravity|Codex>` (default `All`; automatically selects `Antigravity` when `-SkipShell` or `-SkipSkills` is passed without `-HostTarget`), `-CodexDir <dir>` (override sibling `agyrs-codex` marketplace path), `-InstallCodex` / `-InstallCodex:$false` (default `$true` unless `-HostTarget Antigravity`; pass `-HostTarget Codex -InstallCodex:$false` to build only the marketplace bundle), `-PluginDir <dir>` (Antigravity installation target, also used by `-Verify`), `-BinaryPath <exe>`, `-SkipShell` (Antigravity code-only install using `AGENTS.windows-code.md`), `-ShellTools <csv>` (subset of `exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill`; diagnostics run via `agyrs` CLI only), `-ShellEagerTools <csv|none>` (default `exec`), `-ToolLoading <eager|lazy>` (`lazy` removes the `tools` block and passes `--eager-tools none` for Antigravity ACP; `eager` restores eager preloading), `-ShellBashPath <bash.exe>`, `-ScrubEnv` / `-ScrubEnv:$false` (`AGYRS_SHELL_SCRUB_ENV=0` is the default to preserve toolchains; pass `-ScrubEnv` to opt in), `-PreserveEnv <csv>` (set `AGYRS_SHELL_PRESERVE_ENV` allowlist), `-SkipChecks`, `-SkipSkills`, `-SkipRules`, `-ForceTemplates`, `-ForceRules`, `-NoReload` (skip signalling active `--hot-reload` supervisors), `-DryRun` (preview changes under `mcpServers.agyrs` and `rules/AGENTS.md`, with environment values redacted), `-Verify` (verify existing installations without writing).

  Windows MCP registrations enable `--hot-reload` by default. To disable the persistent `--hot-reload` supervisor, set `"AGYRS_HOT_RELOAD": "0"` in `env` of `mcp_config.json`. You can inspect or trigger a live swap manually with `agyrs reload --status` or `agyrs reload`.

Existing unrelated MCP entries, customized `hooks.json`, and locally customized `rules/AGENTS.md` files are preserved on upgrades unless you pass `-ForceTemplates`/`-ForceRules`.

Run `agyrs doctor --json` from the installed bundle to compare `server.plugin_version` from the plugin manifest with `server.package_version` and `server.git_sha` from the running binary.

## Attribution

`agyrs` evolved from a Rust rewrite of [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) (MIT License) merged with the native Windows Rust shell & diagnostics engine (`agyrs-shell`).
