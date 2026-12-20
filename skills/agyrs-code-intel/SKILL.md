---
name: agyrs-code-intel
description: Explore code with agyrs batch_search, quick_outline, read_slices, inspect, trace, analyze and changes. Use for symbol search, navigation, diagnostics and impact mapping.
---

# agyrs-code-intel

## SessionStart snapshot first

- Reuse the `[agyrs startup snapshot]` first. Subagents omit `Git:` and `Diff:`.
- Pass absolute `cwd` where supported. Read small known targets directly.
- Checks and LSPs are hints. Hooks leave LSPs idle. Named sessions show external changes, signature drift and warm diagnostics.
- Replay `cursor.tool` with exact `cursor.arguments` in the same session and `cwd`. `inspect`/`trace` may spill. Restart on drift.
<!-- agyrs:host=codex -->
- In Codex, discover deferred tools by `agyrs` + name. Emit `structuredContent.text` via `text(r.structuredContent?.text ?? r.content)`. `720:` = line 720.
- `store(key,r)` before long output. Recover gaps via `load(key)`.
- Reuse state via `bin/agyrs.exe` with `AGYRS_IPC_DIR=%LOCALAPPDATA%\agyrs-codex\ipc` and `AGYRS_PLUGIN_DATA=%LOCALAPPDATA%\agyrs-codex\data`.
<!-- agyrs:end -->

## `analyze` — Orientation and impact

- Start unfamiliar fixes with `{"action":"task_context","query":"修复缓存失效"}`. Omit `query` for a map. Weak hits may lack callers/tests. Retry by name or file.
- For impact use `symbol` and optional `def_file`. Separate calls, registrations, values and uncertain refs. Reuse `view_rev` as `since_rev` only for the same query. Edit with file `rev`.
- Check `scan_complete`, `results_omitted`, `reasons` and truncation notices. `complete` covers the report or spill read.
- `affected_tests` takes `paths`. `history_impact:true` adds Git co-changes. After edits use `diff_impact` with `with_tests:true`. Zero tests give no coverage.
- Read-only `patch_impact` takes `patch` (`*** Begin Patch` … `*** End Patch`) and optional `with_tests:true`. Check revisions and coverage.
- `task_context` maps the task, `dep_graph` maps imports, `quick_outline` previews structure and `symbol_refs` finds static refs. Check `pack_context` tags `[full]`, `[skeleton]`, `[omitted]`.
- `lsp_status` skips startup. `semantic_refs` and `diagnostics` use LSP with labeled AST fallback. Diagnostics default to 20 dirty files. See `allowed` or `agyrs analyze <action> --help`.
- `semantic_refs` uses `path` for position and `paths` for scope. A lone `paths` file (`agyrs analyze semantic_refs --path`) with a definition or `line` expands to the workspace. A caller with just `symbol` stays scoped. Scope CLI results via `agyrs semantic-refs --scope`.

## `inspect` — One definition and its callers

<!-- agyrs:host=codex -->
See `agyrs inspect` or `agyrs schema --host codex mcp__agyrs__inspect`.
<!-- agyrs:end -->

Pass `symbol` and optional `path` or a file position (1-based line, 0-based UTF-16 column). `mode:"static"` finds definitions, callers and tests without LSP. For hover or implementations use `warm` (ready server), `auto` (default, lazy with fallback) or `required` (needs semantics). Set `timeout_ms` or `type_hints:true`. Preheat with `warmup:true` and `path` only.

## `batch_search` — Locate candidates

- `fuzzy` ranks paths (default 10), `symbol` ranks definitions (`Type::method`), `git` is read-only. Omit `output_mode`.
- `text`/`regex`/`glob`/`ast` support `output_mode:"totals"` per query, `"summary"` for detail or `"count"` per file (per directory for `glob`).
- `text`/`regex` allow `enclosing:true` in `content`, `count` or `summary`. Filter totals via `enclosing_role:"def"` or `"ref"`. `definition_body:true` requires `content` and role `def` or `all`.
- `{"type":"ast","language":"ts","pattern":"pair($X,$X)"}` matches repeated subtrees. `$_` skips one node and `$$$ARGS` captures a list. Ranges are half-open UTF-8 bytes after BOM removal and CRLF normalization. Captures can clip. Edit with source `rev`.
- `query_index` starts at 1. Restart on revision mismatch.
- Save `next_results` until the spill is read. For `format:"jsonl"` use `start_line` through `end_line`. Narrow or raise the budget if no cursor.
- `[lexical]` means text, `[static]` syntax or graph, `[semantic]` LSP. Check `[partial]` and `[weak match; missing: …]`. `[incomplete scan: ...]` counts are lower bounds. Narrow `path`/`glob`, set `encoding` for `text`/`regex`/`ast` or search one file (50 MiB cap).

## `quick_outline` — Large-file AST navigation

`kinds:"callable"` includes methods, `fn` omits them. Use `kinds:"parameter"` for PowerShell. Also covers `.psd1`, `.csproj`, XML, batch labels and SQL columns.

## `read_slices` — Targeted reads

<!-- agyrs:host=antigravity -->
- Pass `resume request` JSON verbatim. Wrap `resume slice` in `slices:[…]`.
<!-- agyrs:end -->
- Ranges/symbols share `max_chars`. Try `skeleton_fallback`. Any `expected_rev` (12 hex) disables dedup for the request.
- `preview_lines:150` takes one plain path. Follow cursors. Resume manually after the last complete line (268 → 269).
- Top-level `dedup:true` skips fully read ranges (`Unchanged`) per session/rev. Trim partial overlaps. Omit to reread.
- Diff one plain path via `since_rev` alone in-session. Reread expired history.

## `trace` — Call paths

Trace forward, reverse or toward `to`. `exclude_tests:true` skips tests. `via_closure` marks possibly deferred calls. Static edges are candidates. `semantic:true` requests LSP Call Hierarchy.

## `changes` — Task evidence

Use a pre-edit `target` for prior, journaled, external and unknown changes. `resume:true` samples evidence from row 0. `read_coverage` shows full and partial reads, gaps and drift. Check `status` before reuse. `unavailable` means missing evidence.

## `verify_delta` — Recorded checks

Select `current_id` in this workspace/session. Check `complete`, `verify` and `tests` separately. `flaky` flags differing results on identical source. `error_labels` lists up to five sanitized labels.

## Read-only CLI fallbacks

Use the `SessionStart` `CLI:`. `agyrs schema --manifest` lists defaults. Keep IPC for history. `--no-ipc` skips the resident index.

`agyrs diagnostics [PATH...]` and `agyrs semantic-refs --symbol NAME [--scope PATH]` accept `--max-chars` (64–200000) and default to 60 results. CLI raises the implicit byte limit. Respect explicit `--max-bytes` and MCP schema limits. `AGYRS_LSP_DISABLE=1` wins. C/C++ uses `clangd.exe` on `PATH` outside the project or an absolute `AGYRS_LSP_CPP_BIN` override.
