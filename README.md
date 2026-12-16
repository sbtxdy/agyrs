<div align="center">

<img src="plugin/assets/logo.svg" alt="agyrs logo" width="84" />

# agyrs

**Native Rust Dual-Engine (MCP Server + CLI) Workbench for AI Coding Agents**

[![CI](https://img.shields.io/github/actions/workflow/status/sbtxdy/agyrs/ci.yml?branch=main&label=CI&style=flat-square&labelColor=0F172A)](https://github.com/sbtxdy/agyrs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/sbtxdy/agyrs?style=flat-square&color=38BDF8&labelColor=0F172A)](https://github.com/sbtxdy/agyrs/releases)
[![GitHub Stars](https://img.shields.io/github/stars/sbtxdy/agyrs?style=flat-square&color=FACC15&labelColor=0F172A)](https://github.com/sbtxdy/agyrs/stargazers)
[![Rust](https://img.shields.io/badge/Rust-1.96%2B%20(Edition%202024)-F97316?style=flat-square&logo=rust&logoColor=white&labelColor=0F172A)](Cargo.toml)
[![Self-contained static analysis](https://img.shields.io/badge/static%20analysis-self--contained-38BDF8?style=flat-square&labelColor=0F172A)](#dual-engine-hybrid-architecture)
[![Platform](https://img.shields.io/badge/platform-Windows-64748B?style=flat-square&labelColor=0F172A)](#quick-start)
[![MIT License](https://img.shields.io/badge/license-MIT-22C55E?style=flat-square&labelColor=0F172A)](LICENSE)

**English** · [简体中文](README.zh-CN.md) · [Quick Start](#quick-start) · [Benchmarks](#benchmarks) · [Architecture](#dual-engine-hybrid-architecture) · [Tool Reference](#tool-reference) · [FAQ](#faq) · [Changelog](CHANGELOG.md)

</div>

<br />

**`agyrs`** is a Windows-only, single-binary Rust **dual-engine (MCP + CLI)** workbench for AI coding agents (Google Antigravity and any standard [MCP](https://modelcontextprotocol.io/) client), with self-contained static analysis. Semantic tools use local language servers, and shell commands use the selected runtime. Originating as a ground-up Rust rewrite of [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) (Node.js, MIT License), it unifies persistent in-memory code intelligence with a native Windows multi-shell & diagnostics engine in one Cargo workspace.

**Benchmarks measured with agyrs v2.0.0**

| Warm Full-Text Search (p50) | 36-File Diff Impact Shrink | Fault-Injection Safety Net | MCP Cold Start & Footprint |
| :---: | :---: | :---: | :---: |
| **`1.6 ms`**<br><sub>**172×** faster than native `pwsh+rg` · **31.6×** faster than `agy-fast`</sub> | **`-96.6%`**<br><sub>`160 KB → 5.4 KB` (**30×** smaller) with cross-file callers</sub> | **`100%`**<br><sub>Tested with strict syntax checking and rollback on verification failure enabled</sub> | **`9.7 ms`**<br><sub>v2.0.0 measured · current default: 15 MCP tools with host-specific eager and inline budgets</sub> |

<p align="center">
  <img src="docs/assets/demo-benchmark-en.gif" alt="Native Tools vs agy-fast v0.3.4 vs agyrs v2.0.0 Benchmark: Latency, Context Compression, Fault Safety Net & Dual-Engine Extras" width="100%" />
</p>

## Quick Start

This guide follows the source tree. The `v5.0.0` ZIP predates `analyze` actions `lsp_status` and `patch_impact`, expanded AST language support and Codex version switching. For an older release, use the README in its ZIP. See the [changelog](CHANGELOG.md) for version details.

> [!WARNING]
> Before upgrading Antigravity, save your own rules, skills and assets outside the plugin directory. The installer removes extra files in managed directories. See the [upgrade guidance](#faq).

### Option 1: Prebuilt Windows Binary (Recommended, No Rust Required)

Download the latest Windows `x86_64` plugin ZIP from [GitHub Releases](https://github.com/sbtxdy/agyrs/releases). It includes `agyrs.exe`, `plugin/`, `codex/`, `skills/`, `docs/`, `specs/` and the sync scripts. Extract it and run the command for your host in PowerShell 7 from the extracted directory.

```powershell
# Install and verify both hosts by default (requires Node.js 20+ and Codex CLI)
pwsh -File scripts/sync-plugin.ps1

# Antigravity only (add -SkipShell for code-only mode)
pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity

# Codex only (requires Codex CLI)
pwsh -File scripts/sync-plugin.ps1 -HostTarget Codex
```

- **Antigravity** installs under `~/.gemini/config/plugins/agyrs/`. The installer replaces `agyrs.exe` even while it is in use, and syncs the MCP configuration, four lifecycle hooks, rules and both skills (`agyrs-code-intel`, `agyrs-edit-shell`). Antigravity-only installs run version and snapshot checks. Run the same command again with `-Verify` for a full integrity check (requires Node.js).
- **Codex** uses the sibling `agyrs-codex` marketplace. `-HostTarget Codex` installs and verifies just Codex. Only the default `-HostTarget All` verifies both hosts and compares the two engine binaries.

After installing Codex, open a new session and check hook trust in `/hooks`. Managed hooks invoke `agyrs hook-codex EVENT`. Older invocations can infer the event from JSON. Update custom hooks that reference `codex_hook.py` using the [Codex template](codex/hooks.json).

### Option 2: Build from Source (Windows)

Building from source requires **Rust 1.96+** (Edition 2024) and a C compiler for Tree-sitter. Install **Node.js 20+** for the default source checks, even for a single host. Antigravity installation verification also uses Node.js. Installing into Codex requires the **Codex CLI**.

```bash
git clone https://github.com/sbtxdy/agyrs.git
cd agyrs
```

```powershell
# Build once, install and verify both Antigravity and Codex
pwsh -File scripts/sync-plugin.ps1
```

Use `-HostTarget Antigravity` or `-HostTarget Codex` for one host. `-SkipShell` selects Antigravity code-only. `-HostTarget Codex -InstallCodex:$false` builds the marketplace only. Set `-PluginDir` for the Antigravity installation or `-CodexDir` for the marketplace. Use `-BinaryPath target/release/agyrs.exe` to reuse a build, `-DryRun` to preview changes and `-Verify` to check existing installations without writing.

Edit host templates in `plugin/` and `codex/`. Both hosts share the engine, `skills/`, logo and license. The Codex package version embeds a content fingerprint for cache refreshes.

> [!TIP]
> **Activating in Antigravity**: Open **Customizations → Installed**, confirm `agyrs` is enabled, and start a **new session** to activate the `SessionStart` snapshot hook and MCP tools.

<details>
<summary>More setup & verification options (generic MCP clients, SessionStart hook, install integrity check)</summary>

#### Minimal Generic MCP Configuration (Windows Unified Binary)

If Antigravity ACP reports that an eager tool is disabled, run `pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity -ToolLoading lazy` and start a new host session. The installer removes the `tools` block and passes `--eager-tools none`. Change `lazy` to `eager` to restore preloading. [Upstream report for ACP 1.5.25 and 1.5.26](https://github.com/INK-Q/agy-fast/issues/185)

Full templates (including `"--hot-reload"` and default budget env vars) live in [`plugin/mcp_config.template.json`](plugin/mcp_config.template.json):

```json
{
  "mcpServers": {
    "agyrs": {
      "command": "C:/path/to/agyrs.exe",
      "args": ["mcp", "--ipc"],
      "tools": {
        "batch_search": { "eager": true },
        "apply_edits": { "eager": true },
        "quick_outline": { "eager": true },
        "read_slices": { "eager": true },
        "exec": { "eager": true }
      }
    }
  }
}
```

- 4-hook lifecycle template (`SessionStart`, `PreToolUse`, `PostToolUse`, `PreInvocation`): [`plugin/hooks.template.json`](plugin/hooks.template.json)
- See the [plugin guide](plugin/README.md) for installer flags, tool selection and environment settings.
- To compare the Antigravity installation with a source checkout, run the following command from the repository root. For a prebuilt ZIP, omit `--check-source`.

```bash
node scripts/verify-install.mjs --check-source
```

- `--check-source` compares the installed engine with `release/agyrs.exe` under `CARGO_TARGET_DIR` (default `target`, relative to the repository root) if present. `--strict-source` treats mismatches in Git revision or local binary as errors. To require an exact binary match, use `node scripts/verify-install.mjs --binary-path <FILE>` or `pwsh -File scripts/sync-plugin.ps1 -Verify -BinaryPath <FILE>` for the selected hosts.
- To verify real host tool calls, run `node scripts/verify-antigravity.mjs` from an authenticated `agy` installation. It checks a Rust search and two symbols against the local CLI, including returned text and file revisions. Pass an agyrs source checkout as the first argument to replay on fixed data. For a frozen baseline add `--oracle output-oracle.json`.
- Run `node scripts/verify-antigravity.mjs --boundary` for an isolated CLI test with synthetic files and a loopback model endpoint. Choose `--bin PATH` or `--plugin-dir DIR` and optionally `--agy PATH`. Normal host verification also accepts `--definitions-dir DIR` for non-default lazy schemas.
- Use `--workflows` to compare definition bodies and revisions, budgeted symbol reads and symbol-scoped edit previews through the installed `agy` host against the same CLI build, and verify per-command `exec_batch` `options` overrides (`verify_compact`).

</details>

## Benchmarks

Measured serially on this real repository (11 Rust crates / 386 source files) plus an isolated 3-file Rust fault sandbox (3–5 serial runs, p50 median), comparing **Antigravity Native Tools**, **`agy-fast v0.3.4`** (persistent Node.js MCP), and **`agyrs v2.0.0`** (persistent Rust MCP) (measured baseline; `v3.0–v5.0` add further hot-path index, AST, `direct_spawn`, `digest`, and verify optimizations on top):

| Benchmark Scenario | Native Tools | `agy-fast v0.3.4` (Node) | `agyrs v2.0.0` (Rust) |
| :--- | :--- | :--- | :--- |
| **MCP Cold Start + Handshake** | No daemon (`pwsh` ~276 ms/call) | `42.0 ms` | **`9.7 ms`** (**4.3×** faster) |
| **Eager Prompt Footprint** | `0 KB` | `11.8 KB` (5 eager `5.2 KB` + rules `6.6 KB`) | **`13.2 KB`** (`v2.0.0` snapshot: 3 eager + 9 lazy, only `+1.4 KB`; current Generic profile: 5 eager + 10 lazy = 15 default MCP tools + opt-in `job_*`) |
| **Single Text Search** (`crates/`) | `pwsh+rg` `275.8 ms` / `34.5 KB` | Cold `82.9 ms` / Warm `50.5 ms` / `3.2 KB` | Cold `29.1 ms` / Warm **`1.6 ms`** (AST filter **`2.7 ms`**) |
| **4-Way Batch Search** (text+regex+glob+git) | 4×`pwsh` `1,291.8 ms` / `35.8 KB` | `71.7 ms` / `4.4 KB` (no AST) | **`42.8 ms`** / `~4.6–6.6 KB` (with AST filter) |
| **1,643-Line File Outline** (`protocol.rs`) | `read_file` 3 turns / `57.3 KB` | Warm `4.9 ms` (regex names, no sigs) | Warm **`0.7–0.8 ms`** (full Tree-sitter sigs) |
| **36-File Commit Impact** (`4cdd2ce`) | `git diff` `301 ms` / `160 KB` | Not available | **`115.7 ms` / `~5.4 KB`** (**30×** smaller + callers) |
| **Dependency Graph & Cycles** (386 files) | Not available | Not available | Cold `152.9 ms` / Warm **`2.7 ms`** (12 cycles) |
| **Fault Injection: Syntax & Compile Fail** | No gate / no rollback (dirty disk) | Written to disk / no rollback (`isError: false`) | **Strict syntax checking blocked the edit. With rollback enabled, failed verification restored the original files.** |
| **51-Test Output Compaction** (`cargo test`) | Raw `5.0 KB` (66 lines) | `258 B` (grabbed doc-tests `0 passed`) | **`425 B`** (accurate `51 passed` + `log_read` paging) |
| **Short Command & 4-Way Parallel Gate** | `pwsh` `276 ms` / 4× `1,581 ms` | `run_checks` **`48.5 ms`** / **`474.5 ms`** | `exec(bash)` `49.1 ms` / `exec_batch(bash)` `504.7 ms` |
| **Background Jobs, Multi-Shell & Diagnostics** | `pwsh` only, no lock tool | Short sync `run_checks` only | **Bash/Pwsh/Py + opt-in `job_*` + 3 CLI diags** |

> In these runs, `agy-fast` used a `5.2 KB` eager schema. Its single short command was 0.6 ms faster and its four-command batch was 30.2 ms faster. Warm `agyrs` text search was about 31× faster and warm outlines about 6×–7× faster. The benchmarks describe the versions in the table.

## Dual-Engine Hybrid Architecture

`agyrs` follows a **hybrid routing model**: it keeps fast built-in single-file reads (`read_file`) and one-hunk tweaks (`edit_file`) untouched, while routing batched search, large-file/directory understanding, multi-file atomic transactions, and terminal governance through one persistent Rust binary:

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-en-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/architecture-en-light.svg" />
    <img alt="agyrs Native Rust Dual-Engine Hybrid Architecture" src="docs/assets/architecture-en-light.svg" width="100%" />
  </picture>
</p>

- **Persistent RAM & External `PLUGIN_DATA` Engine**: OS file watcher (`notify`) + sharded trigram index + LRU content & AST caches with synchronous write-through invalidation on edits and rollbacks. Persistent disk index catalog cache (`AGYRS_INDEX_DISK_CACHE` under `PLUGIN_DATA/index-cache`), `workspace + session` rollback checkpoints (`PLUGIN_DATA`), and read-only large-result spill files (`PLUGIN_DATA/results`) live outside the repository (never writes `.agyrs` into repos). Pass absolute `cwd` whenever supported: even one visible window can share a server with other workspaces.
  - Full index loads use the disk cache by default. Set `AGYRS_INDEX_DISK_CACHE=1` to let scoped searches reuse a complete snapshot from another window sharing the same workspace and private data directory. This can reduce file reads, though verifying the snapshot can increase cold query latency. Set `0` to disable the disk cache.
  - When publishing a snapshot, agyrs removes legacy V1 index files older than 24 hours. The two default Antigravity and Codex IPC directories exchange path invalidations for matching, verified workspace roots. Each host keeps its own sessions and tool calls. Both hosts coordinate writes through `%LOCALAPPDATA%\agyrs-shared\locks`.
- **Code intelligence** uses 19 Tree-sitter grammars and 16 lightweight formats for outlines. Static tools also rank paths, extract skeletons and filter AST matches. `analyze` offers static navigation and lazy `diagnostics` and `semantic_refs` with labeled static fallback. `rename_symbol` converts LSP edits into CAS `apply_edits` commits.
- **Atomic Multi-File Transactions**: Two-phase CAS edits (`expected_rev`), `replace_symbol` & `insert_symbol` AST edits, cross-process write locks, permission-gated pre-commit `format: true` (preserving BOM/encoding/EOL), pre-commit Tree-sitter checks (`syntax_check` defaults to `warn`, `strict` blocks new syntax errors), reverse rollback, workspace `cwd` write & `verify_cwd` confinement (`--writable-dir`, `AGYRS_WRITABLE_DIRS`, multi-root sibling roots, or `AGYRS_ALLOW_OUTSIDE_CWD=1`), persistent `PLUGIN_DATA` session checkpoints (`128 MiB` default via `AGYRS_CHECKPOINT_MAX_BYTES`, preserved across `--hot-reload`), and inline `verify` (`rollback_on_verify_fail: true` restores committed edits on failure, default `false`).
- **Native Windows Processes, Hooks & Auditing**: Clean cold-spawn execution across 3 runtimes (`bash`, `pwsh`, `python`), `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` handle allowlisting, per-command + server-level Windows Job Objects, `HOST_APPROVAL_REQUIRED` safety gate (hands off high-risk/irreversible commands & `ANTIGRAVITY_*` host-token commands to the host), audit log redaction, child environment scrubbing (`AGYRS_SHELL_SCRUB_ENV=1` / `-ScrubEnv`), fail-closed boolean env gates, 4 lifecycle hooks (`SessionStart`, `PreToolUse`, `PostToolUse`, `PreInvocation` coordinating built-in `edit_file|write_file`), 2 consolidated host- and capability-scoped skill guides (`agyrs-code-intel`, `agyrs-edit-shell`; `skill://agyrs-*/SKILL.md`), and Win32 port and file-lock CLI diagnostics with bounded waits.

### Optional Windows features

- Set `AGYRS_INDEX_SHARED=1` in both hosts to share a read-only V3 snapshot under `%LOCALAPPDATA%\agyrs-shared\index-cache`. It includes source text, trigrams and symbols. Only the current user can access the directory. Scoped searches check individual records. `AGYRS_INDEX_DISK_CACHE=0` disables disk reuse. Add `AGYRS_INDEX_USN=1` to reject changed records using the NTFS journal. The cursor stays in each host's `PLUGIN_DATA` and file stamps are always checked.
- To share a workspace index and matching language servers on demand, keep both resident hosts on their default IPC directories and set `AGYRS_WORKSPACE_BROKER=1` in both. A custom IPC directory, endpoint or token, `AGYRS_NO_IPC=1` or `AGYRS_LSP_DISABLE=1` disables the broker. The broker exits after the last client disconnects or its idle timeout expires.
- Set `AGYRS_NATIVE_SCAN=1` for batched directory enumeration or `AGYRS_NATIVE_WATCH=1` for IOCP directory notifications. Unsupported filesystems use the standard scanner or watcher.
- The default build includes all grammars. Run `cargo build --release -p agyrs-app --no-default-features --features slim` to omit C#, PHP and Ruby. Check `agyrs schema --manifest` for the compiled set. Lexical search still works. For files with an omitted grammar, `apply_edits` rejects changes in strict syntax mode, warns in warn mode and skips syntax checks in off mode.
- Set `AGYRS_HOT_RELOAD=1` before starting Codex to enable its supervisor. After verifying the installed package, sync asks running supervisors to switch when idle. `-NoReload` skips the signal on both hosts. A session started without the supervisor needs a restart to pick up the new binary.
- In PowerShell, run `.\bin\agyrs.exe reload --status --json` from the managed Codex version directory. A bare `agyrs` can select a different installation on `PATH`. To switch manually use `.\bin\agyrs.exe reload --codex-version <target-version-name> --expected-sha256 <64-hex-digits>`. Optionally select supervisors with `--plugin-dir <original-or-active-version-directory>`. The supervisor checks the executable, tool contracts and grammar set before switching. An incompatible build leaves the old worker running.

## Tool Reference

The unified surface exposes **15 MCP tools** (Generic: **5 eager**: `batch_search`, `apply_edits`, `quick_outline`, `read_slices`, `exec`; **10 lazy**: `analyze`, `checkpoint`, `changes`, `rename_symbol`, `inspect`, `code_actions`, `trace`, `verify_delta`, `exec_batch`, `log_read`), plus opt-in `job_*` via `-ShellTools`, **2 consolidated skills**, and **4 lifecycle hooks**. `agyrs schema --manifest` lists the built-in catalog, profile defaults, eager sets, inline limits and analysis actions. Use `agyrs schema [TOOL] --pretty` for the selected configuration. See [`specs/NON_GOALS.md`](specs/NON_GOALS.md).

### Code Engine & Lifecycle Hooks (`mcpServers.agyrs`)

| Tool / Hook (MCP / CLI) | Surface | Capability & Key Features |
| :--- | :--- | :--- |
| `batch_search` / `agyrs search` | MCP eager | Parallel `text`, `regex`, `glob`, `fuzzy` path, `symbol` definition, structural `ast` and read-only `git` queries. `text` and `regex` support `enclosing`, definition/reference filtering and comment/string exclusion. Use `definition_body` with `content` results that include definitions. Search supports in-memory trigram filtering, UTF-8/GB18030 detection and `PLUGIN_DATA/results` spills. |
| `changes` / `agyrs changes --target LABEL` | MCP lazy | Read-only checkpoint attribution and verification evidence. CLI requires resident IPC; no command or verification runs. |
| `quick_outline` / `agyrs outline` | MCP eager | Outlines include PowerShell classes, enums and `.psd1` keys, XML/`.csproj`, batch labels and SQL columns. Request PowerShell parameters with `kinds:"parameter"`. `kinds:"callable"` includes both `fn` and `method`. Supports directory `names`, `filter`, `symbols[]`, `exported_only` and `signatures`. |
| `read_slices` / `agyrs read` | MCP eager | File paging, line ranges, matches, AST `symbol`/`symbols[]` with `rev` headers for guarded edits (`expected_rev` / `patch`); `skeleton_fallback` emits compact AST skeleton when exceeding budget |
| `apply_edits` / `agyrs apply` | MCP eager | Atomic multi-file edits, renames, creates & deletes; `replace_symbol` / `insert_symbol` / `delete_symbol`, `hunks[]`, `patch`, `end_target` & `insert`, regex `$1`/`\1`, `format`, `syntax_check`, `strict_rev`, inline `verify` (`verify_timeout_ms`) + `rollback_on_verify_fail`, `[api-impact]` hint |
| `inspect` / `agyrs inspect` | MCP lazy | Definition with revision, hover, implementations, grouped direct callers and Tier-1 tests. Static fallback labels unavailable semantics. |
| `code_actions` / `agyrs code-actions` | MCP lazy | Preview LSP Quick Fix / Auto-Import text edits. Repeat the selection with the full `action_id` or a unique prefix of at least 8 hex digits. Strict CAS honors read-only directories and rejects commands and resource operations. |
| `trace` / `agyrs trace` | MCP lazy | `agyrs trace parse --to emit` for two points, `agyrs trace emit --direction reverse` for callers, forward by default. Narrow by `path`/`line`. Depth 1–8, results 1–200. Static AST by default; `semantic:true` / `--semantic` requests LSP Call Hierarchy. Macros, dynamic dispatch and budget cuts can leave partial evidence. |
| `verify_delta` / `agyrs verify-delta` | MCP lazy | Read-only comparison of recorded results in `all` and `code+verify`. Neither the tool nor the latter profile grants execution. |
| `checkpoint` / `agyrs checkpoint` | MCP lazy | Persistent `PLUGIN_DATA` `workspace + session` undo journal (`mark`/`list`/`diff`/`rollback`), unified with built-in `edit_file\|write_file` via hooks, survives `--hot-reload`, conflict detection on manual edits |
| `analyze` / `agyrs analyze` | MCP lazy | Static `task_context`, `diff_impact`, `patch_impact` (read-only preview of a Codex patch in `patch`), `dep_graph`, `affected_tests`, `symbol_refs`, `repo_map`, `pack_context`, read-only `lsp_status` and lazy `diagnostics` / `semantic_refs`. Check `agyrs analyze <action> --help` or the `allowed` list on a field error. |
| `rename_symbol` / `agyrs rename-symbol` | MCP lazy | Cross-file rename requires local LSP (`rust-analyzer`, `typescript-language-server` / `tsgo` / TS 7, `pyright` / `basedpyright`, `gopls`, `clangd`). Repeat the previewed rename with `plan_id`. CAS defaults to `strict_rev:true` and supports `auto_mark`, checkpoints and `rollback_on_verify_fail` for synchronous `verify`. |
| `agyrs verify` | CLI-only | Noise-compacted build/test runner (`CI=1 NO_COLOR=1`, Cargo multi-target aggregation, grouped root causes with budgeted source excerpts) |
| `session-start` / `hook-pre-tool` / `hook-post-tool` / `hook-pre-invocation` | 4 Hooks | `SessionStart` snapshot, `PreToolUse` read-only guard & pre-edit snapshot for `edit_file\|write_file`, `PostToolUse` `--ipc` cache invalidation, external `checkpoint` commit & AST notices, `PreInvocation` pending notices & git drift check |

### Windows Shell & Diagnostics Engine (`mcpServers.agyrs`)

| Tool (MCP / CLI) | Surface | Capability & Key Features |
| :--- | :--- | :--- |
| `exec` / `agyrs exec` | MCP eager | Clean cold-spawn `bash`/`pwsh`/`python`; `direct_spawn` fast path; per-stream UTF-8, GB18030 and BOM-aware UTF-16LE/BE streaming; `HOST_APPROVAL_REQUIRED` safety gate; `verify_compact` & `digest`; `foreground_wait_ms` handoff (when `job_wait` enabled) or `timeout_ms` tree kill |
| `exec_batch` | MCP lazy | Parallel or sequential command gates (`concurrency`, `fail_fast`, `omit_passing_output`), case-insensitive `mutex` tags to serialize commands in the same batch, lightweight DAG (`id`/`after`/`after_any`, `$OUT_<id>`/`$FILE_<id>`), per-command `options` (`verify_compact`, `digest`) |
| `log_read` | MCP lazy | Spill-backed log paging, dynamic compact screen fit, RE2 `filter_regex`, `verify_compact` / `digest`, `read_hint` line-start jumps, bounded cross-page ANSI/GB18030 recovery |
| `job_start` / `job_wait` / `job_list` / `job_kill` / `job_write` | MCP opt-in (`-ShellTools`) | Managed background jobs (`ready.text` / `ready.port`, `abort_on_text` / `abort_on_error`, graceful `CTRL_BREAK_EVENT` & process-tree cleanup) |
| `agyrs doctor` / `port-listeners` / `file-locks` | CLI-only | Read-only, sanitized Windows diagnostics (`--json`). Check host readiness, TCP listeners by port or `--all` (filter by `--pid`, `--process` or `--address`), and Restart Manager locks on an absolute file or directory path (`--max-depth` 0–8, default 1). |
| `agyrs audit` | CLI-only | Filter local execution logs with `--limit` and `--errors`, or use `--id` without filters to show all retained events for one ID. Both accept `--json` for JSONL output. `agyrs audit clean` prunes expired spill files. |

### Shell output and interactive jobs

- **Build previews.** With `log_read` enabled, MCP `exec` and `exec_batch` default to `options.verify_compact:"auto"`. A completed Cargo, pytest or Go test log of at least 2 KiB can become a smaller `verify_summary` when both the command and text match. Check failures, zero tests, skips and the exit code. Filters, explicit tails, data formats such as JSON or CSV, diffs and ordinary searches keep their usual previews. Use `"off"` to disable recognition. The CLI defaults to ordinary output. Use `agyrs exec --command "cargo test" --verify-compact-auto --log-dir logs` to opt in and retain raw files.
- **Jump to omitted output.** Use `log_id` and `read_hint` to page through the original log. An optional `omitted` field samples declarations, Git file changes and diagnostics in hidden lines. In `L401 @6800`, 401 is the line in that stream and 6800 is the absolute byte offset for `log_read` (`offset_bytes` for stdout, `stderr_offset_bytes` for stderr). Scanning covers up to the first 256 KiB or 16,384 lines per stream. Diff counts cover just the scanned, omitted lines.
- **Batch priorities.** Put `"reserve_output_bytes":2048` directly on an item in `commands[]` to prioritize its existing preview in compact mode. The target is 1–65,536 bytes of escaped JSON content. Command preview limits and `omit_passing_output` still apply. If the shared budget cannot cover the target after failure details and recovery metadata, check `reserve_shortfall_bytes`.
- **Large batches.** If even the statuses need multiple pages, call `cursor.tool` on the same connection with just `cursor.arguments` (`result_cursor`). This reads one more page without running commands. `remaining` counts commands and `results[].index` refers to the original order. Totals and the MCP error flag cover the whole batch. The last eight paged batches are available on that connection. An expired cursor returns an error. Only `resume_id` can continue deferred execution.
- **Downstream data.** Supply `inputs:["build"]` on the consumer. `OUT_build` holds decoded text without terminal CR/LF or NUL, up to 16 KiB per value and 24 KiB total. `FILE_build` is available above 4 KiB, on overflow or when the producer sets `raw_file:true`. Use that flag and read the file for exact bytes. Check item `warnings` for missing bindings, limits and lossy conversions.
- **Diagnostics.** A silent exit 1 from a recognized positive search may carry a no-match hint. The exit code stays 1. Audit `reason` distinguishes `mcp_cancelled`, `foreground_wait_elapsed` and `stop_failed` handoffs from final process termination.

The bundled Codex configuration enables the job tools. Antigravity users can add `-HostTarget Antigravity -ShellTools 'exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill,job_write'` to the sync command to enable all eight shell tools. Use `-DryRun` to review the changes.

For a program that reads a pipe, call the tools on one connection. Replace the sample directory and ID with your absolute workspace and the returned `job_id`.

```text
job_start  {"cwd":"D:/work","command":"cat","interactive":true,"timeout_ms":60000}
job_write  {"job_id":"job-…","stdin":"hello\n"}
job_wait   {"job_id":"job-…","ready":{"text":"hello"},"wait_ms":5000}
job_write  {"job_id":"job-…","close_stdin":true}
job_wait   {"job_id":"job-…","wait_ms":5000}
```

Input uses UTF-8, up to 1 MiB per write. Include any newline yourself. Initial `stdin` precedes later writes. Each job receives writes and EOF in wire order. The session accepts up to 64 pending writes and 8 MiB of input. The write timeout includes queueing (30 s by default, at most 120 s). Check `bytes_written` on cancellation or timeout. Partial delivery closes input. Avoid replay and keep secrets out of programs that may echo data. This is a pipe without a terminal. Ordinary commands and foreground handoffs accept no later writes.

### Comparing changes

1. Use an authorized `agyrs verify --record --session-id dev -- cargo test` before editing. Then `agyrs checkpoint mark before --session-id dev` on the resident server pins that result. Repeat the same command after editing, or use synchronous `apply_edits` with `verify:"cargo test"`, `verify_record:true`, `session_id:"dev"`. Use the same workspace and private `PLUGIN_DATA` throughout.
2. `agyrs verify-delta --checkpoint before --session-id dev --json` compares deduplicated error fingerprints ignoring source positions. Omit the checkpoint for the previous complete matching command, or pass `--baseline ID`. History retains up to 16 runs for seven days. Missing baselines, failed launches, timeouts, incomplete output, stale source, expiry and `0-test` leave the comparison unavailable. `tests:"zero"` means no tests ran. Check `verify` separately for the command outcome. The worktree scan shares the `changes` limits of 4,096 files, 32 MiB and 750 ms. An incomplete snapshot prevents comparison.
3. `agyrs read src/lib.rs --since-rev REV --session-id dev` or `read_slices` with `since_rev` and a plain path returns `Unchanged` or changed functions and a notice for changes outside functions. Use the same resident process. Named sessions get external read drift notices and exported signature hints with up to three caller candidates and warm diagnostics only. SessionStart suggests test commands and available LSPs without running them.
4. `exec` accepts either `command` or `{"program":"node","args":["--version"]}` (`agyrs exec --program node --arg --version`). `program` accepts a local `.exe`, `.cmd` or `.bat` by absolute path or `PATH` name. WinGet `.exe` links retain the link path in `argv[0]`. Omit `shell` and `login`. Admission checks both the requested program and the resolved target and blocks shell interpreters and wrappers. The audit identifies the program without logging argv. Missing programs return `PROGRAM_NOT_FOUND`. Batch arguments that `cmd.exe` cannot represent safely return `SPAWN_FAILED` without shell fallback. Each `exec_batch.commands[]` entry also accepts `program` and literal `args`. Omit `shell` and `login` on the batch and native entries. Set the runtime on individual script entries in mixed batches.
   In `exec_batch`, `after` requires success and `after_any` waits for termination. Use `inputs:["build"]` to wait for complete stdout from `build`, even on a nonzero exit. Without `inputs`, only direct `OUT_` or `FILE_` references to IDs in `after` or `after_any` supply data. A direct `$OUT_build` reference without a binding triggers a warning. Declare indirect inputs explicitly and use `inputs:[]` for no data. `finally:true` waits for ordinary nodes despite `fail_fast`, subject to cancellation, deadlines, handoffs and missing inputs.

### Recording checks and resuming work

- Use `exec` with `verify_record:true` or `agyrs exec --verify-record --command "cargo test"` to record once at exit, including after handoff. `options.verify_compact` controls presentation. `AGYRS_VERIFY_COMMANDS` selects exact commands per workspace, e.g. `{"D:/agyrs":["cargo test"]}`. It matches non-login Bash calls without stdin. Explicit `verify_record:false` takes precedence.
- For interleaved checks, pass `verify_delta` a `current_id` (`--current-id`). Earlier evidence must match workspace, session, runtime, directory, command and inputs. `test_count_drop` reports a decrease when both runs have comparable test totals. `flaky:true` flags a different outcome or error set for the same command on identical source. `error_labels` contains up to five sanitized labels from the current run. For distinct errors, current source hashes, changes, rerun hints and available verification evidence, use `log_read` with a `log_id` or `job_id` and `failure_context:true`. `stale` indicates source drift. Changes observed while a command runs have uncertain attribution. Use `options.encoding` with `failure_context:true` to override log decoding.
- `changes` with `resume:true` (`agyrs changes --resume`) samples checkpoint evidence and includes recent `read_coverage`. When rows are omitted, its cursor starts full detail at row zero. For several jobs, pass `job_ids` to `job_wait` with `mode:"any"` or `"all"` (default) and one `wait_ms` deadline. Check `condition_met` for the wait condition. `complete` requires an observed exit for every job.
- `exec_batch` reports `reason` for failed dependencies, pending upstream work, deadlines and pending finalizers. After all handoffs exit, replay the original request on the same connection with the returned `resume_id`. Only `foreground_wait_ms` may change. Previously started items return `reused:true`. Failed items retain `log_id` and the first diagnostic in `verify_summary` when available. Each ID is single-use and the session retains up to eight pending batches.

## Find, understand and change

`agyrs analyze task_context` has three modes:

- Omit the target for a module map: source file counts, entries, descriptions, local dependencies and test hints. The map reads `Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod`, `*.csproj` and `CMakeLists.txt`. It falls back to entry comments for descriptions, links common local dependencies and samples inline tests.
- Use `--query "cache invalidation"` or pass `{"action":"task_context","query":"修改工具参数 verify_record"}` to `analyze`. Full identifiers, paths and declarations take priority. Ranking uses BM25 over identifier words, Chinese aliases and terms found together in local `AGENTS.md`, READMEs and comments. Check `Local clues` for weak results. Queries accept 64 distinct keywords on a single line up to 512 B. Weak matches list missing terms and may omit inferred callers and tests. The scan covers up to 10,000 code and Markdown files under `cwd`, up to 1 MiB each.
- Before editing, use `--symbol WorkspaceEngine::invalidate_paths --def-file crates/agyrs-core/src/workspace/mod.rs` (MCP: `symbol` and optional `def_file`). No Git diff is needed. Qualify ambiguous symbols or pin a file. Both the top query result and a unique target show possible direct callers, related wrappers sharing a helper, test callers and suggested checks. Static matches can miss dynamic calls or include namesakes. No checks run automatically.

For the same query, pass `view_rev` as `since_rev` (`--since-rev`) to get changed sections. `Unchanged` covers only the displayed evidence. Use `read_slices` for source revisions. Incomplete views omit the token.

Use `{"slices":[{"path":"src/lib.rs"}],"preview_lines":150}` with `read_slices`, or `agyrs read --preview-lines 150 src/lib.rs`, for the beginning of one file. Check the actual coverage, partial lines, omitted count and continuation. Declaration hints are samples. Antigravity also has a separate [opt-in read hook](plugin/hooks.read-preview.template.json). It can only sample the numbered lines delivered by the host. Explicit ranges pass through unchanged.

The hook defaults to off. Preview the change with `pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity -ReadPreviewLines 150 -DryRun`. Remove `-DryRun` to enable it or set `-ReadPreviewLines 0` to disable it. See [Antigravity settings](plugin/README.md#antigravity-settings) for custom hooks.

For repeated reads, use `{"slices":[{"path":"src/lib.rs","symbol":"run"}],"dedup":true}` or `agyrs read src/lib.rs::run --dedup`. Only fully delivered ranges at the same file revision, in the same resident workspace and session, can return `Unchanged` with the revision instead of code. History retains text up to 512 KiB. Missing or expired history, changed files and requests with `expected_rev` use normal reads. Omit `dedup` to reread; do not combine it with single-file `since_rev`.

1. Try `agyrs search -t symbol "parse config"`. The in-memory AST cache indexes CamelCase/snake_case words, paths and the first documentation line. Use `--fuzzy` for file names. Limit `symbol` and `fuzzy` with `max_results` and omit `output_mode` and `enclosing`. `Type::method` prioritizes the matching owner and production definitions. MCP `fuzzy` defaults to 10 results, CLI `-t fuzzy` to 40 and `--fuzzy` to 5. Results must reach half the first match’s quality score, or one quarter for path queries.
2. Call `inspect` with `{"symbol":"parse_config"}` or `{"path":"src/main.rs","line":20,"character":4}`. Lines start at 1, columns count UTF-16 units from 0. Use `read_slices` with `symbol` for just the body. `inspect` in `mode:"static"` skips LSP but still reports callers and suggested tests. Use `warm` for a ready server, `auto` (default) for lazy startup and fallback, or `required` to demand semantic evidence. Set `timeout_ms` for the semantic budget and `type_hints:true` for separate hints. Use `path` for namesakes and distinguish direct calls, registrations, function values and unconfirmed references.
3. Group symbol operations in `edits[].symbol_edits[]`. For JSON, JSONC and TOML, set `config_path` to an existing value’s JSON Pointer and `replacement` to a literal. Group disjoint keys in `hunks[]` on the original snapshot. `tsconfig*.json`, `jsconfig*.json`, `.vscode/*.json` and `biome.json` accept comments and trailing commas.
4. Preview atomic edits with `dry_run:true`. For a formatted preview, also set `format:true` and `preview_format:true` with execution permission. Commit with `plan_id` and the original options, dropping `dry_run` and `preview_format`. With `edits_cached:true`, the same resident server, workspace and session can omit `edits` for up to five minutes. Resend the edits on a cache miss. Preview again if scope, source or final bytes change.
   - You may add `auto_mark:true` for a `first-write` checkpoint. Check inventory coverage in the receipt. With execution permission, a commit can add an allowlisted read-only `verify` such as `git diff --check` if none was previewed. Bind other commands during preview and repeat any bound check unchanged.
5. Before changes, `affected_tests` with `paths` and `history_impact:true` (`--history-impact`) lists up to five co-changed tests from the last twelve matching non-merge commits as separate historical evidence. After edits use `diff_impact` with `with_tests:true`.

`analyze` with `{"action":"lsp_status"}` reads server state without starting a server. Use `path` and optional `language` to include a project root. Use `inspect` with `{"path":"src/main.rs","warmup":true}` to preheat or `agyrs lsp status|warmup|restart|stop` for lifecycle control. `AGYRS_LSP_DISABLE=1` overrides warmup. C/C++ discovers `clangd.exe` on absolute local `PATH` entries outside the project, with `--enable-config=false`. A trusted absolute `AGYRS_LSP_CPP_BIN` takes precedence. An invalid override stops discovery.

`diagnostics` accepts up to 20 files. Expand directories into file paths first. Without paths, it checks up to 20 supported Git dirty files under `cwd` and flags incomplete coverage.

For `semantic_refs`, set `path` to locate the symbol and `paths` to restrict results. A single file in `paths` can trigger a workspace-wide search if it contains the definition or you supply a line. This also applies to `agyrs analyze semantic_refs --path crates/agyrs-core/src/lang.rs --symbol test_base`. To stay in one file, use `agyrs semantic-refs --symbol test_base --scope crates/agyrs-core/src/lang.rs`.

`trace` follows calls forward, reverse or to a target specified by `to`. Use `exclude_tests:true` to skip test paths and inline Rust test items. `via_closure` marks calls inside anonymous functions that may execute later. See `structuredContent.timings` for walk, parse, import resolution, link and render times.

Structural search supports `rs/js/ts/tsx/py/go/c/cpp/cs/ps1/java/bash` in the full build. The `slim` build omits `cs`. Leave out `enclosing` for `ast` queries. `$_` matches one node and `$$$ARGS` matches an argument list. Select `content`, `files_with_matches`, `count` or `summary` with `output_mode`. Broken syntax produces a `[partial]` result.

**Structural edits.** Try `agyrs search -t ast --language ts 'pair($X,$X)'` or send the first object to `batch_search`. Use the **file** `rev` in the second object for `apply_edits` (`agyrs apply --json-stdin`), not the cursor revision.

```json
{"queries":[{"type":"ast","language":"ts","pattern":"pair($X,$X)","path":"src/a.ts"}]}
```
```json
{"dry_run":true,"edits":[{"path":"src/a.ts","expected_rev":"0123456789ab","ast":{"pattern":"pair($X,$X)","replacement":"single($X)"}}]}
```

Tree-sitter accepts one expression or statement (4 KiB) in the languages listed above (source ≤2 MiB). `$X` occupies an identifier position, binds one named node and must recur with the same structure. Matching checks punctuation and skips comments. In PowerShell, `$_.Name` keeps its normal meaning. Content results are JSON lines with path, 1-based line, `rev`, `match_id`, half-open UTF-8 byte ranges and captures on decoded BOM-free, CRLF-normalized text. Capture previews may truncate. The template always uses original slices (`$$` emits `$`). A write defaults to **all** matches per file. `ast.expected_matches` checks the total before `ast.match_id` selects one hit. Each AST entry requires `expected_rev`. Omit `ast.language` to infer it from the file path. `format:true` supports AST rewrites with execution permission. Strict CAS and syntax checks are implicit. The batch rejects `best_effort`, stale, missing or overlapping matches and over 1,000 rewrites per file. Disjoint hunks and symbol edits share that snapshot and transaction. Live LSP synchronization cannot guarantee an isolated overlay for `lsp_check`.

**Task evidence.** Mark a named checkpoint **before** editing. `mark` reports the exclusive rollback anchor, file inventory and pinned verification baseline separately. Each workspace/session retains up to 1,024 labels and four 512 KiB inventories in external `PLUGIN_DATA`. A fifth successful capture identifies the displaced inventory. The rollback anchor follows journal retention. The worktree scan covers up to 4,096 files and 32 MiB within 750 ms. Git HEAD traversal and the fallback scanner have separate limits. Compare regular files with raw HEAD bytes, including tracked dotfiles. Index-only changes, clean filters, ignored paths, untracked hidden files and links are outside this view.

Call `changes` with that `target` in the same workspace/session. `totals` counts rows in each section. Unknown attribution, external drift and net effects precede pre-existing changes and transaction paths. Continue with `cursor.arguments` or `--result-offset N --expected-rev REV`. Restart after any evidence change. An absent inventory, incomplete scan or mixed attribution yields partial evidence. `omitted` counts rows left after this page.

Use `read_coverage:true` in MCP for recent same-session source ranges delivered by `read_slices`, `inspect` and `pack_context`. Check `read_ranges`, `partial_ranges` and `unread_ranges` against the recorded `rev`. If `status` is `changed`, `changed_envelope` bounds the difference when both versions are available. Use the journal and external drift for write attribution.

With managed Codex hooks, a complete `apply_patch` records one transaction per call and deepest declared workspace. Aliases of the same entry share a snapshot. Truncated `PreToolUse` requests are denied. A truncated `PostToolUse` can still record the patch with complete metadata and confirmed success. Check each root for cross-workspace patches and partial checkpoint notices. Older per-file transactions retain their original boundaries.

`last` undoes the most recent transaction. A transaction ID or label keeps that baseline and undoes only later changes. Preview with `agyrs checkpoint rollback last --dry-run`, then pass `--plan-rev REV` (MCP `plan_rev`) with the same target, paths and force option. With `force:true`, the preview compares current disk contents to the restore target. A changed transaction or manual edit requires a new preview. The host controls its own write atomicity. `apply_edits` repeats enabled syntax checks on changed formatter output before acquiring file locks.

To see `verify_delta` in `changes`, record an authorized baseline **before marking**, then repeat the verification after editing. Both the caller and resident server must enable `verify_delta`. Without `--session-id`, the CLI checks `AGYRS_SESSION_ID`, then the resident workspace session, then the local default. Use `--no-ipc` to skip resident discovery. Specify the ID when running concurrent sessions.

Matching workspace, session, checkpoint and source inventories yield `{new,resolved,existing,verify,tests,complete}`. `complete` describes the evidence, `verify` gives the command outcome and `tests` indicates test execution. Missing, partial, stale or mismatched evidence gives `unavailable`. `changes` never executes commands.

**Continuation.** In the same workspace/session, call `cursor.tool` with `cursor.arguments` and the original `cwd`. MCP returns `{cursor, remaining, complete}` in `structuredContent` for code pages and in the log JSON. `remaining` counts pending lines (including a partial line), search matches or readable log bytes from the cursor; unknown counts are `null`. Slice cursors preserve the decoder, `expected_rev` and a zero-based Unicode `start_char` for long lines. A single `ast`, `symbol` or single-line `text`/`regex` content query can resume with `result_offset` and a revision of the ordered prefix, up to the 200-result ceiling. Restart after a revision mismatch. Oversized `inspect` and `trace` reports can return a `read_slices` cursor into an immutable spill snapshot. Save `next_results` if present and resume that search after the spilled page. A tail preview can restart forward log paging at byte 0. If incomplete without a cursor, narrow the query or increase the budget; legacy range hints and byte offsets remain supported.

`analyze` and `batch_search` report `scan_complete`, `results_omitted` and `reasons` from collection and rendering. Check `queries[]` for independent search cursors, with `query_index` starting at 1. A complete source scan can still have more rows to display. Run `node tests/phase1-workflows.mjs --slices` for 240 lines from `8401679` and a synthetic 10,576-byte fixture. Run `node tests/phase1-history.mjs` for cold and warm historical localization. These use Git history and the test binary selected by `AGYRS_UNIFIED_BIN`. The external case requires the `bytes 1.12.2` source in Cargo's offline cache.

**Reproduce the seven coding tasks.** Build with `cargo build --locked --profile drill -p agyrs-app`, then run `node tests/phase1-workflows.mjs` (override `AGYRS_UNIFIED_BIN` for another build). Each isolated Git fixture uses real MCP calls, a 9,800-byte budget, LSP disabled and a Node behavior check that must fail before and pass after the first repair without parameter retries. This measures scripted workflows, not model success. The report counts all `tools/call` attempts; first-pass tasks / tasks; corrected parameter retries / calls; repeated UTF-8 bytes / all bytes of nonempty response text lines within each task after trimming and stripping line-number prefixes (no newlines); and serialized UTF-8 bytes of `{name,arguments}` plus results/errors, excluding protocol envelopes, handshake and external checks.

**Codex results.** When a code tool succeeds with structured metadata, read `structuredContent.text` for the page body and use the adjacent cursor or receipt fields. If a second copy would exceed the wire budget, `content` contains a reference or is empty. Errors and text-only results carry readable text in `content`. The [Codex template](codex/mcp.json) fixes `AGYRS_SHELL_STRUCTURED_CONTENT=0`, so shell tools return one compact JSON copy in `content`. For a separately configured MCP server, set `AGYRS_SHELL_STRUCTURED_CONTENT=1` in its environment to also receive `structuredContent`. Other hosts keep the original response format.

**Scan limits and timeouts**

- `trace` scans up to 10,000 files subject to its 32 MiB total and deadline. `pack_context` accepts up to 512 KiB per file and marks tree entries `[full]`, `[skeleton]` or `[omitted]` within the output budget. In the workspace root `.ignore` or `.antigravityignore`, use `!vendor/` for any `vendor` directory or `!/build/` for the top-level `build` only. Other default exclusions remain in place.
- `AGYRS_LSP_START_TIMEOUT_SECS` sets a fixed startup timeout. By default Rust gets 60 seconds, extendable to 90 seconds with recent progress. Other languages get 35 seconds. `AGYRS_LSP_QUERY_TIMEOUT_SECS` sets the query timeout (default 15 seconds). Both settings accept positive integers up to 120 seconds. Higher values are capped at 120. Zero or invalid values use the defaults. Caller deadlines still apply.
- **Shell output is not masked.** This includes job logs and verification results. Configure redaction in your host before sharing output. Audit records, command previews and diagnostics are still masked. `AGYRS_SHELL_SCRUB_ENV` filters inherited variables only (Codex: `1`; Antigravity and CLI: `0`).
- Windows Shell verification uses the same command checks as `exec`. Children never inherit `ANTIGRAVITY_*`, even via the preserve list. Inline verification runs after edits: check `write` and `rollback` on `HOST_APPROVAL_REQUIRED` before retrying.

## Dual-Shell CLI Quickstart

```bash
# Code Engine CLI
agyrs snapshot .
agyrs outline crates/agyrs-mcp/src/cli/mod.rs --exported --signatures
agyrs read crates/agyrs-core/src/lib.rs:1-40
agyrs search --fuzzy budget pack -p crates
agyrs search -w --role def --code-only "resolve_tool_cwd" -p crates
agyrs apply --json-file patch.json --dry-run --show-diff --syntax-check strict
agyrs apply --path notes.txt --target old --replacement new
agyrs checkpoint mark before-refactor
agyrs analyze --action diff_impact --base main...WORKTREE --with-tests
agyrs diff-impact --base main...WORKTREE --with-tests
agyrs affected-tests crates/agyrs-core/src/lib.rs
agyrs dep-graph crates/agyrs-core/src/lib.rs --direction both
agyrs refs Registry::select --def-file crates/agyrs-app/src/registry.rs --exclude-tests
agyrs repo-map --focus crates/agyrs-core/src --mode auto --max-files 30
agyrs pack crates/agyrs-core/src --from-deps 1 --compress deps --out context.md
agyrs verify --timeout 120 cargo test --workspace
agyrs schema --manifest
agyrs schema batch_search --pretty
agyrs schema --host codex mcp__agyrs__inspect
agyrs schema --profile code --skills --pretty

# Windows Shell & Diagnostics CLI
agyrs doctor --json
agyrs doctor --host codex --performance --json
agyrs doctor --host antigravity --performance
agyrs port-listeners 8080 --check-excluded --json
agyrs port-listeners --all --process node --json
agyrs file-locks "D:\work\build" --max-depth 2 --json
agyrs audit --limit 10
printf '%s' '{"command":"echo ok"}' | agyrs exec --stdin-json
```

Short Git Bash commands such as `cat file.txt | head -5` and `test -f file.txt && tail file.txt` can use verified local tools directly. The fast path requires simple operands and local regular files up to 64 KiB. Uncertain environments, quoting, startup effects or pipeline semantics fall back to Bash. Run `node scripts/bench-shell-startup.mjs --rounds 24` on Windows to compare first and second calls, job profiles and native versus Bash launches. Measurements include MCP overhead. The experiment leaves console isolation in place. Add `--micro` to alternate direct spawn on and off with private consoles on both sides. Each call checks output and exit status. The final three-stage pipeline always runs in Bash.

## FAQ

<details>
<summary><b>Why prefer <code>shell: "bash"</code> over <code>pwsh</code> for short commands and <code>exec_batch</code> on Windows?</b></summary>

Every cold `pwsh.exe` process incurs ~`260–350 ms` of .NET CLR startup overhead. In benchmarks, `exec(bash)` runs `git status` in **`49.1 ms`** (5.6× faster than `pwsh`), and 4-way `exec_batch(bash)` finishes in **`504.7 ms`** vs `934 ms+` for parallel `pwsh`. Use `bash` by default unless the command requires PowerShell syntax.

</details>

<details>
<summary><b>Do 15 default MCP tools bloat the model's context window?</b></summary>

`scripts/prefix-budget.mjs` enforces rule templates `<= 3,000 B`, skill frontmatters `<= 1,000 B`, stable snapshot `<= 4,000 B`, eager schemas `<= 14,000 B`, and combined Turn-0 static prefix `<= 22,000 B`. Total tool count and lazy schema size are reported, not capped. It invokes each host’s SessionStart hook and reports full, plugin-marked and host-measured schema bytes. Pass `--host-measurements <file>` with JSON keyed by profile, each entry containing `toolsListSha256`, `schemaBytes` and `source`. Missing observations appear as `unmeasured`.

MCP detects the client per connection. Override with `AGYRS_HOST_PROFILE=codex|antigravity|generic` or preview with `agyrs schema --host codex`. The Codex plugin enables 20 tools and marks `batch_search`, `read_slices` and `exec` eager. Generic (9,800 B) and Antigravity (10,200 B) also mark `apply_edits` and `quick_outline`. Antigravity CLI 1.5.32 delivered 10,240 bytes intact and clipped a 10,241-byte sample. The template retains 40 bytes of headroom. It uses the plugin’s `tools.*.eager` settings and installed skill files. Generic clients and Codex can read guides through MCP prompts and resources. The host decides which tools to load. `--eager-tools` overrides the server defaults. Execution permissions depend on the selected profile, tools and read-only settings.

The managed Codex template sets `AGYRS_OUTPUT_PROFILE=adaptive`. Exploration uses 16 KiB. `read_slices` uses 24 KiB and can expand to 32 KiB for a complete result. Successful replies with metadata use `structuredContent.text`. Errors and failed checks retain plain text. Before starting Codex, set `AGYRS_OUTPUT_DEDUP=0` to also return plain text when both copies fit the response budget. Larger replies keep the body in `structuredContent.text`. Set `AGYRS_READ_EXPAND=0` to disable read expansion. A separately configured server can restore legacy budgets and mirroring by omitting the profile and both switches. `mcp` and `schema` reject unknown output profiles. Explicit `AGYRS_MAX_INLINE_BYTES` values override the ceiling (1,024–65,536 B). Smaller `max_chars` wins. For single-root `apply_patch`, the hook reports the transaction, file count and checkpoint status. Set `AGYRS_CODEX_PATCH_RECEIPT=0` to suppress success receipts.

Without `job_wait`, MCP runs `exec` and `exec_batch` synchronously. It rejects `foreground_wait_ms`, `verify_foreground_wait_ms` and command timeouts over 120,000 ms before executing commands or writing files. The timeout applies to batch defaults and individual items. Enable `job_wait` for handoff and `job_list` for discovery. `JOB_NOT_FOUND` sets `status_known:false`. Only an observed exit establishes completion. File-lock queries wait up to four seconds, with up to four concurrent Windows probes. Edit lock diagnostics share a three-second allowance and report `file_locks_timed_out` on timeout.

When execution is disabled (`code`, `code+verify` or a tool subset without execution), edit schemas omit execution-only fields such as `format` and `verify*`. The server still enforces permissions. `agyrs schema --skills` shows the skill text and source hashes used for installation. For `HOST_APPROVAL_REQUIRED`, request approval through Codex `exec_command`, Antigravity `run_command`, or the other host's native approval flow.

Compact text-only shell output uses the smaller of the inline budget and `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES` (default `16,384 B`, Antigravity template `10,200 B`). Remove pinned limits to use auto-detection. For read-only spills in `PLUGIN_DATA/results`, give `read_slices` the absolute path and a line range.

</details>

<details>
<summary><b>Does <code>agyrs</code> replace built-in <code>read_file</code> or <code>edit_file</code>?</b></summary>

Use `read_file` for a whole file when you need its full text and know it fits the host budget. For known line ranges, use `read_slices` or a ranged `read_file`. For files of unknown length, locate the symbol with search or outline first. Pass absolute `cwd` even though the API still supports single-root inference. The bundled rules keep ordinary single-file edits (`edit_file` with `Edits[]`), trivial read-only `git` checks, host-token commands (`ANTIGRAVITY_*`), and high-risk remote/destructive commands (via `HOST_APPROVAL_REQUIRED` handoff) on built-in tools, while `PreToolUse`/`PostToolUse` hooks coordinate built-in `edit_file|write_file` with `checkpoint` and `--ipc` invalidation.

</details>

<details>
<summary><b>How do I safely upgrade <code>agyrs.exe</code> while an MCP session is running?</b></summary>

Before upgrading, save personal files outside the Antigravity plugin directory. By default, sync preserves customized `rules/AGENTS.md` and `hooks.json` and reports missing IPC or hook defaults with a `NOTICE`. It removes other visible `rules/` entries and skill directories outside the active set. It also removes extra files inside the managed skills and `assets/`. `-DryRun` previews top-level rule and skill removals but does not list every nested file.

Run `pwsh -File scripts/sync-plugin.ps1` to upgrade and verify both hosts. Add `-HostTarget Antigravity` or `-HostTarget Codex` to select one host. Add `-Verify` for a read-only check.

Antigravity enables hot reload by default. Codex opts in with `AGYRS_HOT_RELOAD=1`. Active supervisors switch workers when idle and keep checkpoints in `PLUGIN_DATA`. Use `-NoReload` to skip the signal for one sync or `AGYRS_HOT_RELOAD=0` to disable the supervisor at startup. From the corresponding plugin root, run `.\bin\agyrs.exe reload --status --json` to check progress. Reload reports separate counts for `reloaded`, `unchanged`, `deferred` and `failed` sessions.

</details>

<details>
<summary><b>Workspace Architecture, Developer Verification & Security</b></summary>

`scripts/hygiene/rust.mjs` checks workspace dependencies, `unsafe` and console switching. `crates/agyrs-shell/tests/architecture.rs` checks the seven-tier shell DAG and production line limits. See [`AGENTS.md`](AGENTS.md) and [`specs/NON_GOALS.md`](specs/NON_GOALS.md) for workflow boundaries.

```bash
# Full L3 verification gate (use `l1 <crate>` / `l2 <crate>` for fast crate-scoped checks)
pwsh -File scripts/check.ps1 l3 -WithE2e
# To build the optimized E2E binary locally with LTO disabled
pwsh -File scripts/check.ps1 l3 -WithE2e -E2eProfile drill
```

See [`SECURITY.md`](SECURITY.md) for trust boundaries & audit redaction, and [`CONTRIBUTING.md`](CONTRIBUTING.md) for contribution gates.

</details>

## Attribution & License

Originated from a Rust rewrite and evolution of [**INK-Q/agy-fast**](https://github.com/INK-Q/agy-fast) (MIT License). Thanks to [INK-Q](https://github.com/INK-Q) for pioneering the Antigravity MCP acceleration workflow, batched tool design, strict context budgets, and visual identity.

Licensed under the [MIT License](LICENSE).
