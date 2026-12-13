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

- For unfamiliar code, `{"action":"task_context"}` maps modules. For a specific task add `query` with an action and subject, e.g. `缓存失效`. If empty, retry with a core identifier or filename, then search directly. No hits do not prove absence.
- For pre-edit impact use `symbol` instead of `query`; add `def_file` for ambiguity. Separate direct callers, wrappers sharing a helper and test callers. These are static candidates; suggested checks have not run.
- For the same request pass `view_rev` as `since_rev` to see changed evidence. **Never use `view_rev` as an edit revision.** Supply only fields for the selected action.
- Static analysis and search expose `scan_complete`, `results_omitted` and `reasons`. Check coverage there even after paging. `complete` tracks the requested report or the current spill read. Source lines can contain literal truncation notices.
- Use `diff_impact` for signature changes, `affected_tests` for test priorities (zero tests means compilation only), `dep_graph` for imports, `repo_map` for ranked symbols and `pack_context` for a bounded bundle.
- `symbol_refs` is static. `semantic_refs` and `diagnostics` request a lazy LSP; check for labeled AST fallback. Without paths, diagnostics target Git-dirty files (up to 20).

## `inspect` — One definition and its callers

For a known symbol, start here. Disambiguate with `path` or use a position (1-based line, 0-based UTF-16 column). Check evidence separately for definition, hover, implementations, callers and tests. Missing or partial results do not rule out other callers. Use `warmup:true` with a path only for explicit LSP startup.

## `batch_search` — Locate candidates

- Batch independent queries. Use `fuzzy` for paths, `symbol` for ranked definitions, `git` for allowed read-only queries (`branch`/`tag` listing only). Start wide scans with `output_mode: "summary"` or `"count"` before `"content"`. `enclosing:true` groups hits by symbol; `definition_body:true` returns a body or range locator.
- Structural example: `{"queries":[{"type":"ast","language":"ts","pattern":"pair($X,$X)"}]}` matches the same subtree twice. Ranges are half-open UTF-8 bytes after BOM removal and CRLF normalization. Capture previews may be clipped. Use the source `rev` for edits, never a cursor revision.
- Replay each `cursor.arguments` with `cursor.tool` in the same `cwd`, preserving revision, offsets and encoding. Multiple queries have independent `queries[]` pages keyed by 1-based `query_index`. Restart the affected query on revision mismatch.
- Save `next_results` before paging a spill and read the absolute spill path by range. For `next_results.format:"jsonl"`, its `start_line` through `end_line` contain the per-query pages in that spill. Resume each search after reading its current results. Without a cursor, narrow the query or raise the budget.
- `[lexical]` means matches, `[static]` syntax or graph evidence, `[semantic]` LSP. Treat `[weak match; missing: …]` as a lead. For `[partial]` check the limits. With `[incomplete scan: ...]`, counts are lower bounds: never claim exhaustive coverage or “no other callers”. Narrow `path`/`glob`, specify `encoding` or target the exact large file (50 MiB direct cap).

## `quick_outline` — Large-file AST navigation

Map a large file before selecting ranges instead of reading it in serial chunks. Use `kinds: "fn,method"` to include methods; `fn` alone omits them.

## `read_slices` — Targeted reads

- Request symbols or exact ranges. Keep the 12-hex file `rev` for `expected_rev`. Multiple targets share `max_chars`; `skeleton_fallback` helps narrow oversized requests. Follow the emitted resume hint or cursor unchanged; read spill files by range.
- For repeated ranges or symbols use top-level `dedup:true`. `Unchanged` replaces ranges fully delivered at that revision in this resident session. Omit `dedup` to recover text.
- For a diff, use `since_rev` with one plain path on the original session and server. Never combine with `dedup`. If history expired, read afresh.

## `trace` — Call paths

Follow calls forward, reverse to callers, or request a path to `to`. Static matches are candidates; use `semantic:true` only for explicit LSP Call Hierarchy.

## `changes` — Task evidence

Use a pre-edit checkpoint `target` to separate prior, journaled and external changes. Treat `unavailable` as missing evidence.

## `verify_delta` — Recorded checks

Compare existing evidence in the same workspace and session. This tool does not run commands; `complete` is not a passing test.

## Read-only CLI fallbacks

Use the `CLI:` binary from `SessionStart` and `agyrs --help`. Where supported, place `--no-ipc` after the subcommand to bypass the resident index, not for history-dependent reads.

`agyrs diagnostics <PATH...> [--max-chars <N>]` and `agyrs semantic-refs --symbol <NAME> [--scope <PATH>]` accept `--max-chars` (64–200000) and default to 60 results. `AGYRS_LSP_DISABLE=1` wins; C/C++ requires a trusted absolute clangd path in `AGYRS_LSP_CPP_BIN`.
