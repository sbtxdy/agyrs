---
name: agyrs-code-intel
description: Explore code with agyrs batch_search, quick_outline, read_slices, inspect, trace, analyze and changes. Use for symbol search, navigation, diagnostics and impact mapping.
---

# agyrs-code-intel

## SessionStart snapshot first

- Check the injected `[agyrs startup snapshot]` before listing files or Git status. Reuse `Workspace:`, `CLI:`, `Project:` and `Layout (2 levels):`. Subagents omit `Git:` and `Diff:`; absence does not mean a clean tree.
- Always pass absolute `cwd` when accepted. For a known small change go straight to the relevant text; use only tools enabled for this connection.
- Detected checks and LSPs are hints, not results. Hooks do not start an LSP. Watch for external changes, signature drift and warm diagnostics in named sessions.
<!-- agyrs:host=codex -->
- In Codex, discover deferred tools as needed. Read `structuredContent.text` when present, otherwise `content`. Use the plugin's `bin/agyrs.exe` with `AGYRS_IPC_DIR=%LOCALAPPDATA%\agyrs-codex\ipc` and `AGYRS_PLUGIN_DATA=%LOCALAPPDATA%\agyrs-codex\data` to reuse the Codex index and session data.
<!-- agyrs:end -->

## `analyze` — Orientation and impact

- `{"action":"task_context"}` maps modules. Add `query` with action and subject (`修复缓存失效`). Retry misses by identifier or file, then search directly. Weak matches list missing terms and may omit callers and tests.
- For impact use `symbol` and optional `def_file`. Distinguish direct calls, registrations, function values and uncertain references. Pass the same query's `view_rev` as `since_rev` for changes. Never edit with it.
- Check `scan_complete`, `results_omitted` and `reasons` after paging. `complete` covers the report or current spill read. Source may contain truncation notices.
- Before editing use `affected_tests` with `paths`. `history_impact:true` adds Git co-change leads. Afterward use `diff_impact` with `with_tests:true`. Zero tests means compilation only.
- Use `dep_graph` for imports, `repo_map` for ranked symbols, `pack_context` for bundles and `symbol_refs` for static references. `semantic_refs` and `diagnostics` request LSP with labeled AST fallback. Diagnostics default to 20 dirty files.
- For `semantic_refs`, use `path` for the cursor and `paths` to restrict results. A single `paths` file alone targets the workspace when it defines the symbol or supplies a `line`. A caller file with only `symbol` stays scoped and can return zero hits. To restrict a definition file too, supply both `path` and `paths` or use CLI `--scope`.

## `inspect` — One definition and its callers

Pass `symbol` and optional `path` or a position (1-based line, 0-based UTF-16 column). Check definition, hover, implementations, callers and tests separately. Use `mode:"static"` for bodies, `warm` for ready servers, `auto` (default) for lazy startup with fallback or `required` for mandatory semantics. `timeout_ms` bounds semantic waits. `type_hints:true` lists hints separately. Preheat with `warmup:true` and a path only.

## `batch_search` — Locate candidates

- Batch independent queries. `fuzzy` finds paths, `symbol` ranks definitions, `git` is read-only (`branch`/`tag` listing only). Start broad scans with `output_mode:"summary"` or `"count"`. `enclosing:true` groups by symbol. `definition_body:true` returns a body or range.
- `{"type":"ast","language":"ts","pattern":"pair($X,$X)"}` matches repeated subtrees. Ranges are half-open UTF-8 bytes after BOM removal and CRLF normalization. Captures can clip. Edit with source `rev`.
- Replay `cursor.tool` and `cursor.arguments` unchanged in the same `cwd`. `queries[]` pages use 1-based `query_index`. Restart a query on revision mismatch.
- Save `next_results` and read the absolute spill path by range before resuming each query. For `format:"jsonl"` use `start_line` through `end_line`. Without a cursor, narrow or raise the budget.
- `[lexical]` means text, `[static]` syntax or graph, `[semantic]` LSP. Treat `[weak match; missing: …]` as a lead. Check `[partial]` limits. `[incomplete scan: ...]` counts are lower bounds. Narrow `path`/`glob`, specify `encoding` or target a single file (50 MiB cap).

## `quick_outline` — Large-file AST navigation

Map a large file before selecting ranges. Use `kinds:"callable"` or `kinds:"fn,method"` to include methods. `fn` alone omits them. PowerShell `.ps1` and `.psm1` support function and parameter ranges.

## `read_slices` — Targeted reads

- Symbols and exact ranges share `max_chars`. Use `skeleton_fallback` for oversized requests. Keep the 12-hex file `rev` for `expected_rev`. Follow resume hints unchanged.
- Top-level `dedup:true` reports `Unchanged` for ranges fully delivered at this revision in this session. Omit it to recover text.
- Diff one plain path with `since_rev` alone on the original session and server. Reread expired history.

## `trace` — Call paths

Follow calls forward, reverse to callers, or request a path to `to`. Static matches are candidates; use `semantic:true` only for explicit LSP Call Hierarchy.

## `changes` — Task evidence

Use a pre-edit checkpoint `target` to separate prior, journaled and external changes. `resume:true` samples the most recent transactions and returns a cursor to full details. Treat `unavailable` as missing evidence.

## `verify_delta` — Recorded checks

Compare existing evidence in the same workspace and session. Use `current_id` to select a run after interleaved checks. `complete` describes comparison coverage. Check `verify` and `tests` separately.

## Read-only CLI fallbacks

Use the `CLI:` binary from `SessionStart` and `agyrs --help`. Where supported, place `--no-ipc` after the subcommand to bypass the resident index, not for history-dependent reads.

`agyrs diagnostics <PATH...> [--max-chars <N>]` and `agyrs semantic-refs --symbol <NAME> [--scope <PATH>]` accept `--max-chars` (64–200000) within an explicit `--max-bytes` limit and default to 60 results. CLI raises its implicit byte budget to fit the requested character count. For MCP, use the active `analyze` schema maximum. `AGYRS_LSP_DISABLE=1` wins. C/C++ requires a trusted absolute clangd path in `AGYRS_LSP_CPP_BIN`.
