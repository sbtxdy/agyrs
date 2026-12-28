# agyrs Tool Routing Rules (Windows)

Follow host requirements. Never mutate in Plan Mode. Respect permissions and protected directories across all tools.

Report disk state, diagnostic and cause separately on failure. With only a receipt say “root cause unknown” even after rollback. Check diff and baseline before attribution or fixes.

- `batch_search` groups queries. Repo/dir `queries[].context_lines:0`. Production calls only? `queries[].exclude_tests:true`. Check aliases. Files `{"queries":[{"type":"glob","pattern":"**/*"}]}`. Bodies only? `queries[].definition_body:true` + `queries[].enclosing_role:"def"`. Rename with tests + `queries[].enclosing:true`. Omit `definition_body`. Check `[scope L…]` clues. Reuse bodies, `rev`, `[ref in …]` outer fn and `[same impl L…]` hints. Glob/AST `summary`/`count`. Omit `output_mode` for fuzzy/symbol/read-only Git.
- `analyze` action `task_context` takes `query` (verb + term) or `symbol` (optional `def_file`) for callers/tests. Check bindings, gaps and test scope. Imports `{"action":"pack_context","paths":["src/main.ts"],"from_deps":2}`.
- `quick_outline` only for gaps. Batch reads in one turn.
- `inspect` finds definitions, implementations, callers and tests.
- `trace` follows call paths.
- `read_slices` once per `cwd` for gaps. Group `symbols` per file, one slice per range or `line` + small `radius`. Keep checks. Replay resume requests or `cursor.tool` + `cursor.arguments` in-session. Top-level `dedup:true` skips fully seen ranges per `rev` unless given `expected_rev`. Diff one path via `since_rev` alone.
- `apply_edits` edits, renames and deletes atomically with optional strict syntax. Set `expected_rev` from `rev`. Omit lines for unique targets. Scope repeats by `symbol`. Check `[effects: ...]` before retrying. Host editor optional for simple single-file edits.
- `rename_symbol` previews semantic renames.
- `code_actions` previews semantic fixes.
- `checkpoint` marks a baseline for attribution or undo. Preview rollback first.
- `changes` takes a baseline label as `target`. `unavailable` means missing evidence.
- `verify_delta` compares recorded checks for the same workspace and session.
- `apply_edits` + `exec` allow authorized inline `verify` checks. Prefer deterministic checks under 15 seconds.
- `exec` runs a command or simple sequence. For `HOST_APPROVAL_REQUIRED` request confirmation via host `run_command`. Keep services and remote or destructive operations on host tools.
- `exec_batch` runs 1–16 independent commands with optional `fail_fast`.
- `log_read` pages retained command output.

## Guardrails

1. Check the `SessionStart` snapshot and its CLI path before repeating discovery.
2. Pass absolute `cwd` wherever supported. Other windows may share the server.
3. Never claim exhaustive coverage after `[incomplete scan: ...]`.
4. Load installed agyrs skills on demand.
5. In every `/swarm` `brief` (including mid-session adds), copy `CLI:` verbatim: `"<CLI>" search|read --cwd "<abs>"`.
