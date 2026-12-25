# agyrs Tool Routing Rules (Windows)

**Failed checks**: Separate disk state, diagnostic and cause per edit. Receipt alone, even after rollback: say "root cause unknown". Check diff and baseline before attribution, fixes or predictions.

1. **Explore** — All calls: `batch_search` including aliases, skip impact. Callers + tests: `analyze` action `task_context`, `symbol`, optional `def_file`. Cite only inline direct calls, [same file] or [import hint], with clear binding and test scope. Check gaps or ambiguity in one `read_slices`. Fixes: `task_context` with `query` (verb + term). Large files: `quick_outline`. Entry + imports: start with `analyze {"action":"pack_context","paths":["src/main.ts"],"from_deps":2}` alone. Read only gaps.
2. **Search** — Files: `batch_search {"queries":[{"type":"glob","pattern":"**/*"}]}`. Use `summary`/`count` for text/regex/glob/ast, `enclosing` only for text/regex. Omit `output_mode` for fuzzy/symbol/read-only git. Call paths: `trace`.
3. **Read** — Same session and `cwd`: replay `cursor.tool` with `cursor.arguments` or pass `resume request` JSON verbatim to `read_slices`. Otherwise start at the first unread line. Top-level `dedup:true` skips fully read ranges at the same `rev` unless any `expected_rev` is set. Omit `dedup` for missing text. Diff one plain path with `since_rev` alone. Edit with `rev`.
4. **Edit** — Host editor requirements take precedence. Otherwise prefer `apply_edits` for atomic multi-file changes, renames/deletes, CAS or strict syntax checks. Omit line numbers for a unique target. For repeated text, scope by `symbol` first. Use `rename_symbol` for semantic renames and `code_actions` to preview fixes. Never mutate in Plan Mode. Check `[effects: ...]` before retrying.

**Code-Only Profile** — Use Antigravity built-ins (`read_file`, `edit_file`/`write_file`) for short, known single-file tasks. Use `agyrs` for exploration or impact checks. Run builds, tests, formatting and authorized Git writes via `run_command`.

Use a named `checkpoint` only for coordinated undo or attribution, then pair its label with `changes` as `target`. Treat `unavailable` as missing evidence.

## Guardrails

1. Use the `SessionStart` snapshot before `ls` / `git status`. `CLI:` gives the executable path.
2. Pass absolute `cwd` wherever supported. Other windows may share the server.
3. Never claim exhaustive coverage when `[incomplete scan: ...]` is reported.
4. Load `agyrs-code-intel` / `agyrs-edit-shell` on demand for schemas, options and recovery.
