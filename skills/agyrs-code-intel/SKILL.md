---
name: agyrs-code-intel
description: Explore code with agyrs batch_search, quick_outline, read_slices, inspect, trace, analyze and changes. Use for symbol search, navigation, diagnostics and impact mapping.
---

# agyrs-code-intel

## SessionStart snapshot first

- Reuse `Workspace:`, `CLI:`, `Project:` and `Layout (2 levels):` from `[agyrs startup snapshot]` before listing files or Git status. Subagents omit `Git:` and `Diff:` even on dirty trees.
- Pass absolute `cwd` where supported. Use enabled tools. Read small known targets directly.
- Detected checks and LSPs are hints. Hooks leave LSPs idle. Named sessions report external changes, signature drift and warm diagnostics.
- Replay `cursor.tool` with `cursor.arguments` in the same session and `cwd`. For oversized `inspect` and `trace` reports this can read a spill snapshot. Restart on drift.
<!-- agyrs:host=codex -->
- In Codex, discover deferred tools with `agyrs` and the tool name. Read `structuredContent.text` or `content`. Use source prefixes (`720:`) for line numbers.
- To reuse Codex state, run the plugin's `bin/agyrs.exe` with `AGYRS_IPC_DIR=%LOCALAPPDATA%\agyrs-codex\ipc` and `AGYRS_PLUGIN_DATA=%LOCALAPPDATA%\agyrs-codex\data`.
<!-- agyrs:end -->

## `analyze` — Orientation and impact

- `{"action":"task_context"}` maps modules. Add `query` with verb and subject (`修复缓存失效`). Retry by identifier or file before searching directly. Weak matches may omit callers and tests.
- For impact pass `symbol` and optional `def_file`. Separate calls, registrations, function values and uncertain references. Reuse `view_rev` as `since_rev` only for the same query, never for edits.
- Check `scan_complete`, `results_omitted` and `reasons` after paging. `complete` covers the report or spill read. Check truncation notices.
- Before editing use `affected_tests` with `paths`. `history_impact:true` adds Git co-change leads. Afterward use `diff_impact` with `with_tests:true`. Zero tests means compilation only.
- For a read-only `patch_impact` preview, pass a `*** Begin Patch` … `*** End Patch` block as `patch`. Use `with_tests:true` for candidate tests. Check source revisions and partial coverage.
- Use `dep_graph` for imports, `repo_map` for ranking, `symbol_refs` for static references. Check `pack_context` tree tags `[full]`, `[skeleton]`, `[omitted]`.
- `lsp_status` reads server state without startup. `semantic_refs` and `diagnostics` request LSP with labeled AST fallback. Diagnostics default to 20 dirty files. Check `allowed` or `agyrs analyze <action> --help` for valid fields.
- `semantic_refs` uses `path` for position and `paths` for scope (CLI `--scope`). A lone `paths` file with a definition or `line` searches workspace-wide. A caller with only `symbol` stays scoped and can miss. Set both to scope a definition.

## `inspect` — One definition and its callers

<!-- agyrs:host=codex -->
Search for `agyrs inspect` or check `agyrs schema --host codex mcp__agyrs__inspect`.
<!-- agyrs:end -->

Pass `symbol` and optional `path` or a position (1-based line, 0-based UTF-16 column). Check definition, hover, implementations, callers and tests separately. Use `mode:"static"` for bodies, `warm` for ready servers, `auto` (default) for lazy startup with fallback or `required` for semantics. Set `timeout_ms` or `type_hints:true`. Preheat with `warmup:true` and a path only.

## `batch_search` — Locate candidates

- Batch queries. `fuzzy` ranks paths (default 10), `symbol` ranks definitions (`Type::method`), `git` is read-only. Start wide with `output_mode:"summary"` or `"count"`. `enclosing:true` groups by symbol. `definition_body:true` gives a body or range.
- `{"type":"ast","language":"ts","pattern":"pair($X,$X)"}` matches repeated subtrees. `$_` skips one node and `$$$ARGS` captures a list. Ranges are half-open UTF-8 bytes after BOM removal and CRLF normalization. Captures can clip. Edit with source `rev`.
- `queries[]` uses 1-based `query_index`. Restart on revision mismatch.
- Save `next_results` until the spill is read. For `format:"jsonl"` use `start_line` through `end_line`. Narrow or raise the budget if no cursor.
- `[lexical]` means text, `[static]` syntax or graph, `[semantic]` LSP. Treat `[weak match; missing: …]` as a lead. Check `[partial]` limits. `[incomplete scan: ...]` counts are lower bounds. Narrow `path`/`glob`, specify `encoding` or target a single file (50 MiB cap).

## `quick_outline` — Large-file AST navigation

Map large files first. `kinds:"callable"` includes methods, `fn` omits them. Request PowerShell parameters with `kinds:"parameter"`. Outlines include `.psd1`, `.csproj`, XML, batch labels and SQL columns.

## `read_slices` — Targeted reads

- Ranges and symbols share `max_chars`. Use `skeleton_fallback` for large requests. Keep the 12-hex file `rev` for `expected_rev`.
- Top-level `dedup:true` reports `Unchanged` for ranges fully delivered at this revision in this session. Omit it to recover text.
- Diff one plain path with `since_rev` alone on the original session and server. Reread expired history.

## `trace` — Call paths

Trace forward, reverse or toward `to`. `exclude_tests:true` skips tests. `via_closure` marks possibly deferred calls. Static edges are candidates. `semantic:true` requests LSP Call Hierarchy.

## `changes` — Task evidence

Use a pre-edit `target` for prior, journaled, external and unknown changes. `resume:true` samples evidence with a cursor from the start. It includes `read_coverage` for recent full and partial reads, gaps and drift. Check `status` before reusing ranges. Treat `unavailable` as missing evidence.

## `verify_delta` — Recorded checks

Select `current_id` in this workspace/session. Check `complete`, `verify` and `tests` separately. `flaky` flags differing results on identical source. `error_labels` lists up to five sanitized labels.

## Read-only CLI fallbacks

Use the `SessionStart` `CLI:` binary. `agyrs schema --manifest` lists built-in defaults. Keep IPC for history. `--no-ipc` bypasses the resident index.

`agyrs diagnostics [PATH...]` and `agyrs semantic-refs --symbol NAME [--scope PATH]` accept `--max-chars` (64–200000) and default to 60 results. CLI raises the implicit byte limit. Respect explicit `--max-bytes` and MCP schema limits. `AGYRS_LSP_DISABLE=1` wins. C/C++ uses `clangd.exe` on `PATH` outside the project or an absolute `AGYRS_LSP_CPP_BIN` override.
