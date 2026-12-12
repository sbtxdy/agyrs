---
name: agyrs-code-intel
description: Read-only code intelligence via agyrs (SessionStart snapshot, batch_search w/ fuzzy & enclosing, quick_outline, read_slices w/ skeleton_fallback & spill, analyze 8 actions, lazy LSP diagnostics/semantic-refs CLI). Use for multi-probe search, >800L AST navigation, or impact mapping.
---

# agyrs-code-intel

Read-only reconnaissance, AST navigation, and static / lazy-LSP analysis via `mcpServers.agyrs` (`agyrs_agyrs`) or the `CLI:` binary path from `SessionStart`.

## 1. SessionStart Snapshot First

- Treat detected test commands and available LSPs as hints, not evidence. Hooks never start an LSP. In a named session, watch for external read drift and exported signature changes with up to three candidate callers and warm diagnostics.
- `read_slices` accepts `since_rev` with one plain path or on a path-only slice. Reuse the original session and resident server. `Unchanged` is distinct from expired or missing history. CLI: `agyrs read src/lib.rs --since-rev REV --session-id ID`.
- Use lazy `trace` with `symbol`, optional `path`/`line`, `direction: forward|reverse|path`, `to` and optional `to_path`/`to_line`. CLI: `agyrs trace parse --to emit --max-depth 4`. Pass `semantic: true` only for explicit LSP Call Hierarchy; static matches and partial paths are not proof of runtime dispatch.

- Read the injected `[agyrs startup snapshot]` already in context before calling `ls`, `find`, or `git status`.
- Extract `Workspace:`, `CLI:` (direct executable path), `Project:` manifests/scripts, `Layout (2 levels):`, and (in main sessions) `Git:` + `Diff:` summary.
- Subagent sessions intentionally omit volatile `Git:`/`Diff:` lines so the static prefix stays byte-identical across KV caches.
- In single-workspace setups, omit `cwd` on tool calls; pass absolute `cwd` only for multi-root, cross-directory, or explicit external targets.

## 2. Parallel & Fuzzy Search (`batch_search`)

Pack `1–20` independent queries into one `batch_search` call instead of sequential searches.

- **Query types**: `"text"`, `"regex"`, `"glob"`, `"git"` (read-only allowlist; `branch`/`tag` listing only), `"fuzzy"` for paths, `"symbol"` for definitions ranked by identifier words, path and first doc line, and `"ast"` for syntax patterns. Try `{"queries":[{"type":"symbol","pattern":"parse config"}]}`.
- **Structural search**: `{"queries":[{"type":"ast","language":"ts","pattern":"pair($X,$X)"}]}` matches a complete expression or statement with the same named subtree twice. Use `rs/js/ts/tsx/py`, not regex flags. Each JSON line includes path, source `rev`, 1-based line, captures and half-open UTF-8 byte ranges after BOM removal and CRLF normalization. Use the source `rev` for edits, never the cursor revision. A capture preview may be truncated.
- **Task evidence**: `changes` with `target` set to a pre-edit checkpoint label separates pre-existing, journaled and external changes in the same workspace/session without executing commands. Missing evidence or mixed ownership is partial/unknown. `verify_delta: "unavailable"` is not a passing verification.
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

Use the host's range reader or `read_slices` for known files `<= 800` lines. For unfamiliar directories or `> 800`-line files:

1. **`quick_outline`**: Discover structure first (`view: "auto" | "names" | "standard"`, `kinds`, `exported_only: true`, `signatures: true`, `filter`, or exact `symbols[]`). Use `kinds: "fn,method"` to include methods; `fn` alone reports omitted methods. For imports, use `analyze` with `action: "dep_graph"`.
2. **`read_slices`**: Fetch exact line ranges (`start_line`/`end_line`, `line` + `radius`), AST `symbol` / `symbols[]`, `kind`, `context_lines`, and `encoding`.
   - Every slice returns a `[rev:<12hex>, <N>L]` header (e.g. `== path [rev:<12hex>, 42L] ==`) usable as `expected_rev` in `apply_edits`.
   - **Multi-symbol balancing**: Passing multiple targets shares `max_chars` fairly; resume clipped items with the emitted `[resume slice: ...]` or `[resume request: ...]` hint.
   - **`skeleton_fallback`**: When a requested symbol or slice would exceed budget or misses exact span rules, `read_slices` supports `skeleton_fallback` to emit a compact AST skeleton summary so you can target inner spans without wasting context.
   - **Spill handling**: Read ranges from the reported read-only spill path. Use the connection's advertised byte limit, not a fixed character count.

## 4. Deep Intelligence (`analyze`)

For one definition, use the separate `inspect` tool first: `{"symbol":"parse_config"}` or `{"path":"src/main.rs","line":20,"character":4}`. Supply `path` for ambiguity; 1-based lines, 0-based UTF-16 columns. Check evidence per section: definition, hover, implementations, callers grouped by enclosing function and Tier-1 tests. Missing or partial information is not proof of absence. Optional `{"path":"src/main.rs","warmup":true}` starts the local server explicitly. `AGYRS_LSP_DISABLE=1` wins; `AGYRS_LSP_CPP_BIN` opts in to a trusted absolute clangd path.

`analyze` is a lazy read-only MCP tool unifying 8 actions (6 Tree-sitter & import-graph actions plus 2 lazy-LSP actions); call it with `action` + `paths` / `path` / `symbol` / `focus` / options (strict closed schema with no `target` key):

| Action | Purpose & Key Parameters |
| :--- | :--- |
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
- Never scan repo-wide with `output_mode: "content"` before triaging with `summary`/`count`, and never read `> 800`-line files in serial 200-line `read_file` chunks.

## 6. Read-Only CLI Fallbacks

When working inside subagent shells or outside MCP, invoke the `CLI:` binary from `SessionStart` (automatically reuses resident `agyrs --ipc` index; pass `--no-ipc` to bypass):

- `agyrs snapshot [DIR]` — generate a SessionStart snapshot payload directly.
- `agyrs search` — run single or batched queries (`--fuzzy`, `--json-stdin`).
- `agyrs outline <FILE_OR_DIR>` — print AST outline.
- `agyrs read <FILE>:N-M` (or `<FILE>::<SYMBOL>`) — emit sliced code + `rev`.
- `agyrs analyze <ACTION>` (or `diff-impact`, `dep-graph`, `affected-tests`, `refs`, `repo-map`, `pack`) — run static impact & graph queries from shell.
- `agyrs diagnostics <PATH...> [--severity <LEVEL>] [--max-chars <N>]` — lazy-start an installed LSP server (`rust-analyzer`, `typescript-language-server` / TS 7 `tsc.exe --lsp`, `pyright`, `gopls`) for live type diagnostics.
- `agyrs semantic-refs <FILE> --line <N> --character <C>` or `agyrs semantic-refs --symbol <NAME> [--scope <PATH>]` — query LSP references or scoped AST fallback. `--character` is a 0-based UTF-16 column. Both commands accept `--max-chars` (64–200000) and default to 60 results. Manage servers via `agyrs lsp status|warmup|restart|stop`; disable via `AGYRS_LSP_DISABLE=1`.
