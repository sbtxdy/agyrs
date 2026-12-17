---
name: agyrs-code-intel
description: Explore code with agyrs batch_search, quick_outline, read_slices, inspect, trace, analyze and changes. Use for symbol search, navigation, diagnostics and impact mapping.
---

# agyrs-code-intel

## SessionStart snapshot first

- Before listing files or Git status, reuse `Workspace:`, `CLI:`, `Project:` and `Layout (2 levels):` from `[agyrs startup snapshot]`. Subagents omit `Git:` and `Diff:`.
- Pass absolute `cwd` where supported. Use enabled tools. Read small known targets directly.
- Checks and LSPs are hints. Hooks leave LSPs idle. Named sessions show external changes, signature drift and warm diagnostics.
- Replay `cursor.tool` with `cursor.arguments` in the same session and `cwd`. Large `inspect`/`trace` reports can spill to snapshots. Restart on drift.
<!-- agyrs:host=codex -->
- In Codex, discover deferred tools by `agyrs` + name. Read `structuredContent.text` or `content`. `720:` marks line 720.
- To reuse Codex state, run the plugin's `bin/agyrs.exe` with `AGYRS_IPC_DIR=%LOCALAPPDATA%\agyrs-codex\ipc` and `AGYRS_PLUGIN_DATA=%LOCALAPPDATA%\agyrs-codex\data`.
<!-- agyrs:end -->

## `analyze` — Orientation and impact

- `{"action":"task_context"}` maps modules. Add a verb and subject in `query` (`修复缓存失效`). Retry by identifier or file. Weak matches may omit callers and tests.
- For impact pass `symbol` and optional `def_file`. Distinguish calls, registrations, function values and uncertain refs. Use `view_rev` as `since_rev` only for the same query. Use file `rev` for edits.
- Check `scan_complete`, `results_omitted`, `reasons` and truncation notices. `complete` covers the report or spill read.
- `affected_tests` with `paths` suggests checks. `history_impact:true` adds Git co-changes. After edits use `diff_impact` with `with_tests:true`. Zero tests give no coverage.
- For read-only `patch_impact` pass `*** Begin Patch` … `*** End Patch` as `patch`. Set `with_tests:true` for suggestions. Check revisions and coverage.
- `dep_graph` maps imports, `repo_map` ranks files, `symbol_refs` finds static refs. Check `pack_context` tags `[full]`, `[skeleton]`, `[omitted]`.
- `lsp_status` skips startup. `semantic_refs` and `diagnostics` use LSP with labeled AST fallback. Diagnostics default to 20 dirty files. See `allowed` or `agyrs analyze <action> --help`.
- `semantic_refs` uses `path` for position and `paths` for scope. A lone `paths` file (`agyrs analyze semantic_refs --path`) with a definition or `line` expands to the workspace. A caller with just `symbol` stays scoped. Scope CLI results via `agyrs semantic-refs --scope`.

## `inspect` — One definition and its callers

<!-- agyrs:host=codex -->
See `agyrs inspect` or `agyrs schema --host codex mcp__agyrs__inspect`.
<!-- agyrs:end -->

Pass `symbol` and optional `path` or a file position (1-based line, 0-based UTF-16 column). `mode:"static"` finds definitions, callers and tests without LSP. For hover or implementations use `warm` (ready server), `auto` (default, lazy with fallback) or `required` (needs semantics). Set `timeout_ms` or `type_hints:true`. Preheat with `warmup:true` and `path` only.

## `batch_search` — Locate candidates

- `fuzzy` ranks paths (default 10), `symbol` ranks definitions (`Type::method`), `git` is read-only. Omit `output_mode`.
- For `text`, `regex`, `glob` or `ast`, use `output_mode:"totals"` per query, `"summary"` for a breakdown or `"count"` per file (per directory for `glob`).
- `text`/`regex` allow `enclosing:true` in `content`, `count` or `summary`. Filter totals via `enclosing_role:"def"` or `"ref"`. `definition_body:true` requires `content` and role `def` or `all`.
- `{"type":"ast","language":"ts","pattern":"pair($X,$X)"}` matches repeated subtrees. `$_` skips one node and `$$$ARGS` captures a list. Ranges are half-open UTF-8 bytes after BOM removal and CRLF normalization. Captures can clip. Edit with source `rev`.
- `queries[]` uses 1-based `query_index`. Restart on revision mismatch.
- Save `next_results` until the spill is read. For `format:"jsonl"` use `start_line` through `end_line`. Narrow or raise the budget if no cursor.
- `[lexical]` means text, `[static]` syntax or graph, `[semantic]` LSP. Check `[partial]` and `[weak match; missing: …]`. `[incomplete scan: ...]` counts are lower bounds. Narrow `path`/`glob`, set `encoding` for `text`/`regex`/`ast` or search one file (50 MiB cap).

## `quick_outline` — Large-file AST navigation

Map large files first. `kinds:"callable"` includes methods, `fn` omits them. Use `kinds:"parameter"` for PowerShell. Also covers `.psd1`, `.csproj`, XML, batch labels and SQL columns.

## `read_slices` — Targeted reads

- Ranges and symbols share `max_chars`. Try `skeleton_fallback` for large reads. Keep the 12-hex `rev` for `expected_rev`.
- One plain path accepts top-level `preview_lines:150`. Check omissions and cursor.
- Top-level `dedup:true` reports `Unchanged` for fully delivered ranges at this revision/session. Omit to reread.
- Diff one plain path via `since_rev` alone on the same server/session. Reread expired history.

## `trace` — Call paths

Trace forward, reverse or toward `to`. `exclude_tests:true` skips tests. `via_closure` marks possibly deferred calls. Static edges are candidates. `semantic:true` requests LSP Call Hierarchy.

## `changes` — Task evidence

Use a pre-edit `target` for prior, journaled, external and unknown changes. `resume:true` samples evidence from row 0. `read_coverage` shows full and partial reads, gaps and drift. Check `status` before reuse. `unavailable` means missing evidence.

## `verify_delta` — Recorded checks

Select `current_id` in this workspace/session. Check `complete`, `verify` and `tests` separately. `flaky` flags differing results on identical source. `error_labels` lists up to five sanitized labels.

## Read-only CLI fallbacks

Use the `SessionStart` `CLI:`. `agyrs schema --manifest` lists defaults. Keep IPC for history. `--no-ipc` skips the resident index.

`agyrs diagnostics [PATH...]` and `agyrs semantic-refs --symbol NAME [--scope PATH]` accept `--max-chars` (64–200000) and default to 60 results. CLI raises the implicit byte limit. Respect explicit `--max-bytes` and MCP schema limits. `AGYRS_LSP_DISABLE=1` wins. C/C++ uses `clangd.exe` on `PATH` outside the project or an absolute `AGYRS_LSP_CPP_BIN` override.
