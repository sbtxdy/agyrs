# agyrs Tool Routing Rules (Windows)

Follow host requirements. Never mutate in Plan Mode. Respect permissions and protected directories across all tools.

When a check fails, report the disk state, diagnostic and cause separately. With only a receipt, say “root cause unknown” even after rollback. Check the diff and baseline before attributing failures or proposing fixes.

- `batch_search` finds files with `{"queries":[{"type":"glob","pattern":"**/*"}]}`. For all calls include aliases. Use `summary` or `count` for text, regex, glob and AST. Use `enclosing` only for text or regex. Omit `output_mode` for fuzzy, symbol and read-only Git.
- `analyze` action `task_context` accepts a verb and term in `query`. For callers and tests use `symbol` and optional `def_file`. Cite direct calls only with clear binding and test scope. Check gaps and ambiguous references. For an entry and its imports start with `{"action":"pack_context","paths":["src/main.ts"],"from_deps":2}`.
- `quick_outline` maps large files.
- `inspect` finds definitions, implementations, callers and tests.
- `trace` follows call paths.
- `read_slices` accepts a verbatim resume request. In the same session and `cwd`, replay `cursor.tool` with `cursor.arguments`. Otherwise resume at the first unread line. Top-level `dedup:true` skips fully read ranges at the same `rev` unless any `expected_rev` is set. Omit it for missing text. Diff one plain path with `since_rev` alone.
- `apply_edits` supports atomic multi-file changes, renames, deletes, version checks and strict syntax. Use the file's `rev`. Omit line numbers for unique targets. Scope repeats by `symbol`. Check `[effects: ...]` before retrying. Ordinary edits within one file can use the host editor.
- `rename_symbol` previews semantic renames before applying them.
- `code_actions` previews semantic fixes before applying them.
- `checkpoint` marks a baseline for attribution or coordinated undo. Preview rollback first.
- `changes` accepts a known baseline label as `target`. Treat `unavailable` as missing evidence.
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
