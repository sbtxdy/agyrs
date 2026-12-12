---
name: agyrs-code-intel
description: Explore code with agyrs batch_search, quick_outline, read_slices, inspect, trace, analyze and changes. Use for symbol search, navigation, diagnostics and impact mapping.
---

# agyrs-code-intel

Read-only code navigation, AST search, and static / lazy-LSP analysis via `mcpServers.agyrs` or the `CLI:` binary path from `SessionStart`.

## 1. SessionStart Snapshot First

- Treat detected test commands and available LSPs as hints, not evidence. Hooks never start an LSP. In a named session, watch for external read drift and exported signature changes with up to three candidate callers and warm diagnostics.

- Read the injected `[agyrs startup snapshot]` already in context before calling `ls`, `find`, or `git status`.
- Extract `Workspace:`, `CLI:` (direct executable path), `Project:` manifests/scripts, `Layout (2 levels):`, and (in main sessions) `Git:` + `Diff:` summary.
- Subagent sessions intentionally omit volatile `Git:`/`Diff:` lines so the static prefix stays byte-identical across KV caches.
- Pass absolute `cwd` in Codex and for multi-root, cross-directory, or external targets. Antigravity can infer a single workspace.
- In Codex, discover deferred tools as needed. Read `structuredContent.text` when present, otherwise `content`. The default inline limit is 16,384 bytes. Use the plugin's `bin/agyrs.exe` with `AGYRS_IPC_DIR=%LOCALAPPDATA%\agyrs-codex\ipc` and `AGYRS_PLUGIN_DATA=%LOCALAPPDATA%\agyrs-codex\data` to reuse the Codex index and session data.

## 2. Parallel & Fuzzy Search (`batch_search`)

Pack `1–20` independent queries into one `batch_search` call instead of sequential searches.

- **Query types**: `"text"`, `"regex"`, `"glob"`, `"git"` (read-only allowlist; `branch`/`tag` listing only), `"fuzzy"` for paths, `"symbol"` for definitions ranked by identifier words, path and first doc line, and `"ast"` for syntax patterns. Try `{"queries":[{"type":"symbol","pattern":"parse config"}]}`.
- **Structural search**: `{"queries":[{"type":"ast","language":"ts","pattern":"pair($X,$X)"}]}` matches a complete expression or statement with the same named subtree twice. Use `rs/js/ts/tsx/py`, not regex flags. Each JSON line includes path, source `rev`, 1-based line, captures and half-open UTF-8 byte ranges after BOM removal and CRLF normalization. Use the source `rev` for edits, never the cursor revision. A capture preview may be truncated.
- **Continuation**: When `structuredContent.complete` is false, replay `cursor.arguments` with `cursor.tool` in the same `cwd`. Keep `expected_rev`, offsets and encoding; restart on revision mismatch. Save `next_results` before paging a spilled search. Its cursor resumes the next results after that spill. Without a cursor, narrow the query or raise the budget.
- **Widen then narrow**: Run wide scans with `output_mode: "summary"` or `"count"` (combine with `enclosing: true` for per-file symbol hit counts) before `"content"`.
- **Noise filters**: Use `glob` (`"*.rs,!tests/"`), `file_type`, `max_depth`, `exclude_tests: true`, `exclude_comments: true`, `exclude_strings: true`, `word_boundary: true`, and `multiline: true`.
- **AST-aware hits**: Set `enclosing: true` and `enclosing_role: "def" | "ref"` to group matches by enclosing symbol. `definition_body: true` returns the body plus a 12-hex CAS `rev` when it fits the request budget, otherwise a `read_slices` locator.
- **Spilled outputs**: Pass the absolute spill path to `read_slices` with `start_line` and `end_line`. If disabled, use the host's range reader. Don't repeat the original search.
- **Evidence**: `[lexical]` reports matches, `[static]` uses syntax or graph evidence, `[semantic]` uses LSP. `[partial]` indicates incomplete coverage or display; review the accompanying limits before assuming there are no more hits.

```json
{
  "queries": [
    { "type": "fuzzy", "pattern": "budget pack", "path": "crates/agyrs-outline" },
    { "type": "text", "pattern": "build_static_snapshot_prefix", "enclosing": true, "definition_body": true },
    { "type": "git", "pattern": "log -n 5 --oneline" }
  ]
}
```

## 3. Large-File AST Navigation (`quick_outline` → `read_slices`)

- Use `read_slices` with `since_rev` and one plain path in the original session and resident server. Expired history requires a fresh read. CLI `agyrs read src/lib.rs --since-rev REV --session-id ID`.
- For repeated symbol or range reads, pass `dedup:true` (`agyrs read src/lib.rs::run --dedup`). An `Unchanged` header replaces only ranges fully delivered in this resident session at the same revision. Omit it to recover the body. Keep cursors unchanged; do not mix `dedup` with `since_rev`.

Use the host's reader for full text only when needed and known to fit its budget. Use `read_slices` for specific ranges. For unfamiliar directories or files of unknown or excessive size:

1. **`quick_outline`**: Discover structure first (`view: "auto" | "names" | "standard"`, `kinds`, `exported_only: true`, `signatures: true`, `filter`, or exact `symbols[]`). Use `kinds: "fn,method"` to include methods; `fn` alone reports omitted methods. For imports, use `analyze` with `action: "dep_graph"`.
2. **`read_slices`**: Fetch exact line ranges (`start_line`/`end_line`, `line` + `radius`), AST `symbol` / `symbols[]`, `kind`, `context_lines`, and `encoding`.
   - Every slice returns a `[rev:<12hex>, <N>L]` header (e.g. `== path [rev:<12hex>, 42L] ==`) usable as `expected_rev` in `apply_edits`.
   - **Multi-symbol balancing**: Passing multiple targets shares `max_chars` fairly; resume clipped items with the emitted `[resume slice: ...]` or `[resume request: ...]` hint.
   - **`skeleton_fallback`**: When a requested symbol or slice would exceed budget or misses exact span rules, `read_slices` supports `skeleton_fallback` to emit a compact AST skeleton summary so you can target inner spans without wasting context.
   - **Spill handling**: Read ranges from the reported read-only spill path. Use the connection's advertised byte limit, not a fixed character count.

## 4. Deep Intelligence (`analyze`)

- Use `trace` with `symbol`, optional `path`/`line`, `direction: forward|reverse|path`, `to` and optional `to_path`/`to_line`. Pass `semantic: true` only for explicit LSP Call Hierarchy. Treat static matches as candidates.
- Use `changes` with a pre-edit checkpoint `target` to separate prior, journaled and external changes. `verify_delta: "unavailable"` means evidence is missing.

For one definition, use the separate `inspect` tool first: `{"symbol":"parse_config"}` or `{"path":"src/main.rs","line":20,"character":4}`. Supply `path` for ambiguity; 1-based lines, 0-based UTF-16 columns. Check evidence per section: definition, hover, implementations, callers grouped by enclosing function and Tier-1 tests. Missing or partial information is not proof of absence. Optional `{"path":"src/main.rs","warmup":true}` starts the local server explicitly. `AGYRS_LSP_DISABLE=1` wins; `AGYRS_LSP_CPP_BIN` opts in to a trusted absolute clangd path.

Start with `analyze` and `{"action":"task_context"}` for entries, responsibilities, local dependencies and test hints. Add `query` for a task such as `log paging` or `缓存失效`. For pre-edit impact use `symbol` instead, optionally with `def_file`. Distinguish direct callers, other wrappers sharing a helper and test callers. These are static candidates; suggested checks never execute. Reuse `view_rev` as `since_rev` for the same target to see changed sections. It tracks displayed evidence only and cannot serve as an edit revision.

`analyze` is a lazy read-only MCP tool with a closed schema. Supply only the options for the selected action.

| Action | Purpose & Key Parameters |
| :--- | :--- |
| `task_context` | Module map, ranked task or pre-edit impact (`query` or `symbol` with optional `def_file`, `since_rev`, `max_chars`) |
| `diff_impact` | AST diff summary, `[SIG CHANGED]` alerts, caller lookup (`with_callers`), merge-base `base` (`main...WORKTREE`), `staged`, `with_tests` |
| `dep_graph` | Static import/reverse-dep graph (`direction: "both" \| "deps" \| "rdeps"`, `depth`, `detect_cycles`), resolves TS/JS config `extends`/`references` |
| `affected_tests` | Prioritizes owning packages and direct tests (T1), then modules (T2) and downstream checks (T3). Zero tests means compilation only. |
| `symbol_refs` | AST definitions + import-ranked callers (`def_file`, `exclude_tests`) |
| `repo_map` | Personalized PageRank over imports + AST skeletons (`focus`, `diff`, `mode: "auto" \| "signatures" \| "names"`, `max_files`) |
| `pack_context` | Dependency-expanded / skeleton-compressed context bundle (`from_deps`, `compress: "none" \| "deps" \| "skeleton"`, `diff`, `include`/`exclude`) |
| `diagnostics` | Lazy-LSP diagnostics for `path` / `paths` (`severity`); omit both for Git dirty files (up to 20). Tree-sitter fallback is labeled on the first line. |
| `semantic_refs` | LSP references at `path` + (`line` + `character` 0-based UTF-16, or `symbol` auto-resolved via AST/source), `include_declaration`; falls back to AST `symbol_refs` (`symbol`) |

## 5. Coverage Honesty Redline

- If output contains `[incomplete scan: ...; matches are a lower bound]` (e.g., `> 8 MiB` files, unreadable entries, non-UTF-8 encoding, or cap truncation), **never** claim exhaustive coverage or "no other callers".
- Narrow `path` / `glob`, pass explicit `encoding` (`gbk`/`gb18030`/`utf-16le`), or inspect a large file directly by setting `path` to that exact file (50 MiB direct cap).
- Treat `[weak match; missing: …]` as a search lead, not proof. Check the candidate before editing. Never scan repo-wide with `output_mode: "content"` before triaging with `summary`/`count`, and never read large files in serial 200-line `read_file` chunks.

## 6. Read-Only CLI Fallbacks

Use the `CLI:` binary from `SessionStart`. For commands supporting `--no-ipc`, place it after the subcommand to bypass the resident `agyrs mcp --ipc` index.

- `agyrs snapshot [DIR]` — generate a SessionStart snapshot payload directly.
- `agyrs search` — run single or batched queries (`--fuzzy`, `--json-stdin`).
- `agyrs outline <FILE_OR_DIR>` — print AST outline.
- `agyrs inspect --symbol NAME` and `agyrs trace parse --to emit --max-depth 4` — locate a definition and explore direct calls.
- `agyrs changes --target LABEL` — review task evidence.
- `agyrs read <FILE>:N-M` (or `<FILE>::<SYMBOL>`) — emit sliced code + `rev`.
- `agyrs analyze <ACTION>` (or `diff-impact`, `dep-graph`, `affected-tests`, `refs`, `repo-map`, `pack`) — run static impact & graph queries from shell.
- `agyrs diagnostics <PATH...> [--severity <LEVEL>] [--max-chars <N>]` — lazy-start an installed LSP server (`rust-analyzer`, `typescript-language-server` / `tsgo` / TS 7 `tsc.exe --lsp`, `pyright` / `basedpyright`, `gopls`, or opt-in C/C++ `clangd` via `AGYRS_LSP_CPP_BIN`) for live type diagnostics.
- `agyrs semantic-refs <FILE> --line <N> --character <C>` or `agyrs semantic-refs --symbol <NAME> [--scope <PATH>]` — query LSP references or scoped AST fallback. `--character` is a 0-based UTF-16 column. Both commands accept `--max-chars` (64–200000) and default to 60 results. Manage servers via `agyrs lsp status|warmup|restart|stop`; disable via `AGYRS_LSP_DISABLE=1`.
