---
name: agyrs-cli
description: Standalone agyrs CLI playbook (snapshot, search, outline, read, apply, checkpoint, diff-impact, dep-graph, affected-tests, verify) for subagents and shell/CI fallback.
---

# `agyrs` CLI Playbook (No-MCP / Shell Fallback)

Use directly for CLI-only analysis/diagnostics (`diff-impact`, `dep-graph`, `affected-tests`, `verify`, `snapshot`, `doctor`, `wsl-doctor`, `port-listeners`, `file-locks`) or when **`agyrs` MCP tools are unavailable** (subagents, sandboxes, CI, shell pipes). When MCP tools are loaded, `diff-impact`, `dep-graph`, and `affected-tests` still reuse the resident `--ipc` workspace caches automatically; prefer MCP directly for the 12 loaded tools for lower Windows latency.

## Command Selection

| Goal | Command | Key Notes |
| :--- | :--- | :--- |
| Orient in repo (<50 ms) | `agyrs snapshot [DIR] [--stable-prefix]` | Static-first manifests + 2-level tree, then Git (`3600 B` cap; `--stable-prefix` omits Git) |
| Map symbols / dirs / APIs | `agyrs outline [FLAGS] <PATHS...>` | 18 Tree-sitter + 14 lightweight formats; dirs auto-use compact `--view names` (<=200 files); `-k/--kinds`, `--signatures`, `-f`, exact `-s/--symbol Parent::member` |
| Read slices / symbols + `rev` | `agyrs read <LOCATORS...>` | Ranges (`file:10-40`), hit windows (`file:42` / `file:42~8`), or symbol bodies (`file::Sym`, `file::Sym~5`, `file::::TopSym`, `-C N`) with `rev` hashes |
| Search / glob / read-only git | `agyrs search [FLAGS] <PATTERN>` | Single query (`--max-depth 1..=32`, `--role def\|ref`, `--code-only`, `-m count --enclosing`); 1–20 queries via `--json-stdin` |
| Atomic edits (1–100 files) | `agyrs apply --json-stdin\|--json-file <FILE>` | CAS + rollback, flat single-hunk shorthand or `hunks[]`, whole-line `end_target`/`insert`, `--syntax-check strict\|warn`, `--strict-rev`, `--verify-timeout-ms`, `--rollback-on-verify-fail`, `[api-impact]` |
| Session checkpoint / undo | `agyrs checkpoint <mark\|list\|diff\|rollback>` | Resident IPC session edits (`rollback last`, `diff TARGET [--path FILE]...`, selective `rollback TARGET --path FILE --dry-run`) |
| AST diff & caller blast radius | `agyrs diff-impact [FLAGS] [PATHS...]` | `+`/`-`/`[SIG CHANGED]` + cross-file callers (`--base ref\|a..b\|a...b\|main...WORKTREE`, `--staged`, `--with-tests`; with `HEAD`, omitting `--base` matches `--base HEAD`; before the first commit, `--base HEAD` fails and omitting `--base` hides staged new files — use `--staged`) |
| Suggest affected tests | `agyrs affected-tests [FLAGS] [PATHS...]` | Narrow Cargo/JS/Py/Go test commands for diff or paths (`--base`, `--staged`, `--cwd`, `--max-bytes`, `--timeout`, `--no-ipc`) |
| Static module dep graph | `agyrs dep-graph [FLAGS] <PATHS...>` | Zero-LSP deps/rdeps & focus cycles (TS/JS workspaces + tsconfig refs/extends, Rust/Py/Go/C/C++/Vue/Svelte; `-d deps` forward-only) |
| Compact build/test check | `agyrs verify [FLAGS] [--] <COMMAND...>` | Captures up to 8 MiB, folds green noise, extracts failures (`CI=1 NO_COLOR=1`) |
| Inspect MCP JSON schemas | `agyrs schema [TOOL] [--pretty]` | Sync single-source schema dump (accepts MCP name or CLI alias) |

## Core Usage Patterns

```bash
# Orient, outline & slice
agyrs snapshot . --max-bytes 3600
agyrs outline crates/agyrs-outline/src --kinds struct,enum,fn
agyrs outline crates/agyrs-mcp/src/cli/mod.rs --exported --signatures
agyrs read src/a.ts::Service::handle src/lib.rs:42~8 src/huge.rs:1500-3000

# Search (single flags or 1-20 parallel JSON queries)
agyrs search -w --role def --code-only "resolve_tool_cwd" -p crates/agyrs-core
agyrs search -m count --enclosing -w "resolve_tool_cwd" -p crates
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

# Diff impact, affected tests, dep graph, verify & schema
agyrs diff-impact --base main...WORKTREE --with-tests
agyrs affected-tests crates/agyrs-core/src/lib.rs
agyrs dep-graph crates/agyrs-core/src/lib.rs --direction both --depth 2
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
- Keep `--max-bytes` bounded in agent turns: Default `9800 B` protects context windows; raise only when piping/redirecting.
- Never use `sed`/`perl`/`python` regex one-liners to patch source files when `agyrs apply` is available.
