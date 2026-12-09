---
name: agyrs-cli
description: Standalone agyrs CLI playbook (snapshot, search, outline, read, apply, checkpoint, diff-impact, dep-graph, affected-tests, refs, repo-map, pack, verify) for subagents and shell/CI fallback.
---

# `agyrs` CLI Playbook (No-MCP / Shell Fallback)

Use the CLI for standalone work and for analysis or diagnostics that the current MCP session does not expose. Run `agyrs help` to choose a command, `agyrs help COMMAND` for its arguments, and `agyrs schema TOOL --pretty` for the MCP input contract.

## Core Usage Patterns

```bash
# Orient, outline & slice
agyrs snapshot .
agyrs outline crates/agyrs-outline/src --kinds struct,enum,fn
agyrs outline crates/agyrs-mcp/src/cli/mod.rs --exported --signatures
agyrs read src/a.ts::Service::handle src/lib.rs:42~8 src/huge.rs:1500-3000

# Search (single flags or 1-20 parallel JSON queries)
agyrs search -w --role def --code-only "resolve_tool_cwd" -p crates/agyrs-core
agyrs search -m count --enclosing -w "resolve_tool_cwd" -p crates
agyrs search --fuzzy budget pack -p crates/agyrs-outline
agyrs search -t glob --kind directory --max-depth 2 "*"
agyrs search -t glob -i --file-type ts "**/*,!tests/"
agyrs search -t git -- log --oneline -n 10
agyrs search --json-stdin <<'EOF'
[
  { "type": "glob", "pattern": "**/*.rs", "with_stats": true },
  { "type": "text", "pattern": "run_apply_edits", "word_boundary": true, "enclosing": true }
]
EOF

# Atomic edit (dry-run diff first, then commit) & resident IPC checkpoints
agyrs apply --dry-run --show-diff --syntax-check strict --json-stdin <<'EOF'
{ "edits": [{ "path": "src/config.rs", "target": "const TIMEOUT: u64 = 30;", "replacement": "const TIMEOUT: u64 = 60;" }] }
EOF
agyrs checkpoint mark before-refactor
agyrs checkpoint diff before-refactor
agyrs checkpoint rollback before-refactor --path src/config.rs --dry-run

# Diff impact, affected tests, dep graph, refs, repo-map, pack, verify & schema
agyrs diff-impact --base main...WORKTREE --with-tests
agyrs affected-tests crates/agyrs-core/src/lib.rs
agyrs dep-graph crates/agyrs-core/src/lib.rs --direction both --depth 2
agyrs refs Client::new --def-file src/client.rs --exclude-tests
agyrs repo-map --focus src/api --mode auto --max-files 30
agyrs pack src/api --from-deps 1 --compress deps --out context.md
agyrs verify --timeout 120 cargo test -p agyrs-mcp
agyrs schema batch_search --pretty
# Warm-index reuse: auto-reuses active `agyrs mcp --ipc` (pass `--no-ipc` or `AGYRS_NO_IPC=1` to bypass).
```

## Exit Code & Effect Contract

- **`0` (stdout)**: Succeeded. With `apply --verify`, committed edits exit `0` even if `verify` prints `[FAIL]` unless `--rollback-on-verify-fail` is set (rolls back and exits `1`).
- **`1` (stderr)**: Tool/business failure (unreadable file, CAS conflict, `apply` abort/`best_effort` partial failure, `verify` fail/timeout).
- **`2` (stderr)**: CLI usage error, invalid flag, missing `--json-file`, or malformed JSON.
- **`apply` headers**: `[effects: none]` (safe to fix & retry); `[effects: applied — edits committed; do NOT re-apply, fix forward]` (exit `0`, fix forward); `[effects: unknown — inspect disk state before retrying]` (check disk & `git status`).

## Red Flags

- Never pass multiline source through shell flags: feed `apply` via `--json-file` or single-quoted `<<'EOF'` heredoc.
- Always put `--` before patterns or git flags starting with `-` (e.g. `agyrs search -t git -- diff --stat`).
- Keep output bounded in agent turns. Raise `--max-bytes` only when redirecting the result.
- Never use `sed`/`perl`/`python` regex one-liners to patch source files when `agyrs apply` is available.
