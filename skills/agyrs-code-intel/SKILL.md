---
name: agyrs-code-intel
description: Explore code with agyrs batch_search, quick_outline, read_slices, inspect, trace, analyze and changes. Use for symbol search, navigation, diagnostics and impact mapping.
---

# agyrs-code-intel

## Workspace

- Read `[agyrs startup snapshot]` if present. Subagents usually omit `Git:`/`Diff:`.
- Pass absolute `cwd` where supported. Read small known files directly. Use `rev` for source, `view_rev` for reports.
- Checks/LSPs are hints. Hooks leave LSPs idle. Named sessions show external edits, signature drift and warm diagnostics.
- Replay exact `cursor.tool` + `cursor.arguments` in-session at the same `cwd`. Restart on drift.

## `analyze`

- `action:"task_context"` + `symbol` (optional `def_file`) finds callers/tests. Check binding, role and gaps.
<!-- agyrs:host=generic -->
- All calls: check the symbol and its aliases with `symbol_refs` and `def_file`.
<!-- agyrs:end -->
- Try `query` (verb + term), then name/file. Omit both for a map. Recheck via `view_rev` → `since_rev`.
- Check `scan_complete`, `results_omitted`, `reasons`, truncation. `complete` covers report/spill reads.
- `affected_tests` + `paths` accepts `history_impact:true` for Git co-changes. After edits use `diff_impact` + `with_tests:true`.
- `patch_impact` previews LF-separated `patch` blocks on one base (`*** Begin Patch` … `*** End Patch`). Check revisions and caps. Optional `with_tests:true`. P1 → P2 links calls before clipping. JS/TS covers relative imports, aliases, one re-export, stale paths and basic TS arity.
- `dep_graph` maps imports. `pack_context` + `paths` + `from_deps:2` adds two hops. Reuse `[full]`, fill `[skeleton]`/`[omitted]` gaps.
- `lsp_status` skips startup. `diagnostics` defaults to 20 dirty files. Check unsupported paths and AST fallback before trusting zero issues.
- `semantic_refs` uses `path` for position, `paths` for scope. With only `paths:[file]`, a definition or `line` searches the workspace. Caller + `symbol` stays scoped. `def_file` pins AST fallback. Pair `line` with `character` or `symbol`.

## `inspect`

Use `symbol` (optional `path`) or 1-based line + 0-based UTF-16 column. `mode:"static"` finds definitions, callers and tests. For hover/implementations use `warm`, `auto` (default, lazy) or `required`. Tune `timeout_ms`/`type_hints`. Preheat via `warmup:true` + `path`.

## `batch_search`

<!-- agyrs:host=antigravity -->
- All calls: search for the symbol and its aliases, skip impact.
<!-- agyrs:end -->
- Batch `**/*term*` globs with literal `text`.
- Repo/dir `text`/`regex` default to `context_lines:0`. List files via `glob` + `**/*`.
- Omit `output_mode` for `fuzzy` (top 10 paths), `symbol` (`Type::method`) and read-only `git`.
- Text/regex/glob/AST take `output_mode:"totals"` per query, `"summary"` for top hits or `"count"` per file (glob per dir). Single-line text/regex count matching lines.
- Find production callers via `queries[].exclude_tests:true` + `enclosing:true` (`[ref in fn …]`).
- Batch exact text/regex names in `content` + `queries[].definition_body:true`. Reuse `[def …]`, `rev`, `[same impl L…]` hints.
- For renames check both names, tests, bindings and final refs. For Rust `[scope L…]`/`rev` use `enclosing:true` on small method queries without context or `definition_body`. `definition_body:false` skips previews.
- `enclosing:true` labels content/count/summary. `enclosing_role:"def"`/`"ref"` filters even totals.
- AST needs `language`. `pair($X,$X)` matches equal nodes. `$_` skips one, `$$$ARGS` captures a list. Half-open UTF-8 offsets use LF text without BOM. Captures may clip.
- `query_index` starts at 1. Read `[spill Q2 L60-74]` at L60–74. Keep `next_results` (`jsonl` uses `start_line`/`end_line`). Narrow if no cursor.
- `[lexical]` text, `[static]` syntax/graph, `[semantic]` LSP. Check weak hits. `[partial]` counts are lower bounds. Narrow `path`/`glob`. Text/regex/AST take `encoding`. Single-file text allows 50 MiB, AST 8 MiB raw/2 MiB normalized.

## `quick_outline`

`kinds:"callable"` covers `fn` (including Rust impl members) and `method`. A directory defaults the batch to exported names. Use `view:"standard"` for signatures, `kinds:"parameter"` for PowerShell. Supports `.psd1`, `.csproj`, XML, batch labels and SQL columns.

## `read_slices`

<!-- agyrs:host=antigravity -->
- Pass `resume request` JSON verbatim. Wrap `resume slice` in `slices:[…]`.
<!-- agyrs:end -->
- Omit `max_chars` for previews. Try `preview_lines:80` on one plain path, `skeleton_fallback` for long symbols. `expected_rev` (12 hex) disables dedup.
- Use one call per `cwd`, `symbols` per file, one slice per range (`start_line`/`end_line`, ≤30 expanded selectors). Prefer `line` + small `radius`. Keep checks.
- Top-level `dedup:true` skips seen ranges (`Unchanged`) per session/rev. Omit to reread.
- `since_rev` alone diffs one plain path in-session. Reread expired history.

## `trace`

Trace static candidates forward, backward or toward `to`. `exclude_tests:true` skips tests. `[via_closure]` may defer calls. `semantic:true` tries LSP Call Hierarchy.

## `changes`

Pass the pre-edit label as `target` (default `initial`). Review prior, journaled, external and unknown changes. `resume:true` samples from row 0. Check `status` and `read_coverage`. Gaps or disabled comparison can give `unavailable`.

## `verify_delta`

Use `current_id` in-session. Check `verify` and `tests`. For `incomplete`/`stale` read the original receipt. Only `compared` has `summary.complete`. `flaky` flags variance on identical source. `error_labels` lists ≤5 sanitized labels.

## Read-only CLI fallbacks

Use `CLI:` if given. See `agyrs schema --manifest`. Keep IPC for history.

`agyrs diagnostics [PATH...]` and `agyrs semantic-refs --symbol NAME [--scope PATH]` take `--max-chars` (64–200000) and default to 60 results. CLI may raise implicit byte limits. Respect `--max-bytes` and MCP caps. Static CLI needs `AGYRS_LSP_DISABLE=1` + `--no-ipc`. Set server env at startup. C/C++ needs `clangd.exe` on `PATH` outside the project or absolute `AGYRS_LSP_CPP_BIN`.
