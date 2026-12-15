---
name: agyrs-code-intel
description: Explore code with agyrs batch_search, quick_outline, read_slices, inspect, trace, analyze and changes. Use for symbol search, navigation, diagnostics and impact mapping.
---

# agyrs-code-intel

## SessionStart snapshot first

- Before listing files or Git status, reuse `Workspace:`, `CLI:`, `Project:` and `Layout (2 levels):` from `[agyrs startup snapshot]`. Subagents omit `Git:` and `Diff:` even on dirty trees.
- Pass absolute `cwd` when accepted. Use enabled tools only. For small known changes read the relevant text directly.
- Detected checks and LSPs are hints. Hooks leave LSPs idle. Named sessions report external changes, signature drift and warm diagnostics.
<!-- agyrs:host=codex -->
- In Codex, discover deferred tools with `agyrs` plus the tool name. Read `structuredContent.text` or fall back to `content`. Locate lines by source prefix (`720:`) since headers shift row numbers.
- To reuse Codex state, run the plugin's `bin/agyrs.exe` with `AGYRS_IPC_DIR=%LOCALAPPDATA%\agyrs-codex\ipc` and `AGYRS_PLUGIN_DATA=%LOCALAPPDATA%\agyrs-codex\data`.
<!-- agyrs:end -->

## `analyze` — Orientation and impact

- `{"action":"task_context"}` maps modules. Add `query` with action and subject (`修复缓存失效`). Retry misses by identifier or file, then search directly. Weak matches list missing terms and may omit callers and tests.
- For impact use `symbol` and optional `def_file`. Distinguish direct calls, registrations, function values and uncertain references. Pass the same query's `view_rev` as `since_rev` for changes. Never edit with it.
- Check `scan_complete`, `results_omitted` and `reasons` after paging. `complete` covers the report or current spill read. Source may contain truncation notices.
- Before editing use `affected_tests` with `paths`. `history_impact:true` adds Git co-change leads. Afterward use `diff_impact` with `with_tests:true`. Zero tests means compilation only.
- Use `dep_graph` for imports, `repo_map` for ranked symbols, `pack_context` for bundles and `symbol_refs` for static references. `semantic_refs` and `diagnostics` request LSP with labeled AST fallback. Diagnostics default to 20 dirty files.
- For `semantic_refs`, `path` sets the cursor and `paths` limits results (CLI `--scope`). A lone `paths` file with a definition or `line` searches the workspace. A caller with only `symbol` stays scoped and can miss. To scope a definition, set both `path` and `paths`.

## `inspect` — One definition and its callers

<!-- agyrs:host=codex -->
Search for `agyrs inspect` or check `agyrs schema --host codex mcp__agyrs__inspect`.
<!-- agyrs:end -->

Pass `symbol` and optional `path` or a position (1-based line, 0-based UTF-16 column). Check definition, hover, implementations, callers and tests separately. Use `mode:"static"` for bodies, `warm` for ready servers, `auto` (default) for lazy startup with fallback or `required` to require semantics. Bound waits with `timeout_ms`. `type_hints:true` adds hints. Preheat with `warmup:true` and a path only.

## `batch_search` — Locate candidates

- Batch independent queries. `fuzzy` ranks paths (default 10), `symbol` ranks definitions (try `Type::method`), `git` is read-only. Start wide scans with `output_mode:"summary"` or `"count"`. `enclosing:true` groups by symbol. `definition_body:true` returns a body or range.
- `{"type":"ast","language":"ts","pattern":"pair($X,$X)"}` matches repeated subtrees. `$_` skips one node and `$$$ARGS` captures a list. Ranges are half-open UTF-8 bytes after BOM removal and CRLF normalization. Captures can clip. Edit with source `rev`.
- Replay `cursor.tool` and `cursor.arguments` in the same `cwd`. `queries[]` uses 1-based `query_index`. Restart on revision mismatch.
- Save `next_results` and read the absolute spill path by range before resuming. For `format:"jsonl"` use `start_line` through `end_line`. If no cursor, narrow or raise the budget.
- `[lexical]` means text, `[static]` syntax or graph, `[semantic]` LSP. Treat `[weak match; missing: …]` as a lead. Check `[partial]` limits. `[incomplete scan: ...]` counts are lower bounds. Narrow `path`/`glob`, specify `encoding` or target a single file (50 MiB cap).

## `quick_outline` — Large-file AST navigation

Map large files first. For methods use `kinds:"callable"` or `kinds:"fn,method"`. `fn` omits them. PowerShell `.ps1` and `.psm1` support function and parameter ranges.

## `read_slices` — Targeted reads

- Symbols and exact ranges share `max_chars`. Use `skeleton_fallback` for oversized requests. Keep the 12-hex file `rev` for `expected_rev`. Follow resume hints unchanged.
- Top-level `dedup:true` reports `Unchanged` for ranges fully delivered at this revision in this session. Omit it to recover text.
- Diff one plain path with `since_rev` alone on the original session and server. Reread expired history.

## `trace` — Call paths

Trace forward, reverse or toward a `to` target. `exclude_tests:true` skips tests. `via_closure` marks potentially deferred calls in anonymous functions. Static edges are candidates. `semantic:true` requests LSP Call Hierarchy.

## `changes` — Task evidence

Use a pre-edit checkpoint `target` to separate prior, journaled and external changes. `resume:true` samples the most recent transactions and returns a cursor to full details. Treat `unavailable` as missing evidence.

## `verify_delta` — Recorded checks

Compare evidence in one workspace and session. Select interleaved runs with `current_id`. Check `complete` for coverage and `verify` and `tests` separately.

## Read-only CLI fallbacks

Use the `SessionStart` `CLI:` binary and `agyrs --help`. Where supported, `--no-ipc` after the subcommand bypasses the resident index. Keep IPC for history reads.

`agyrs diagnostics <PATH...> [--max-chars <N>]` and `agyrs semantic-refs --symbol <NAME> [--scope <PATH>]` accept `--max-chars` (64–200000) within an explicit `--max-bytes` limit and default to 60 results. CLI raises its implicit byte budget to fit the requested character count. For MCP, use the active `analyze` schema maximum. `AGYRS_LSP_DISABLE=1` wins. C/C++ requires a trusted absolute clangd path in `AGYRS_LSP_CPP_BIN`.
