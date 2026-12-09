---
name: agyrs-atomic-refactor
description: Atomic multi-file edits and compact TDD verification via agyrs (apply_edits / agyrs apply + verify). Use for coordinated 2-100 file changes, CAS, or rollback.
---

# Atomic Multi-File Refactor & Compact Verify Loop (`agyrs`)

## 4-Step Execution Protocol

### 1. Lock Scope & Read Exact Context
- Multi-root sibling roots are auto-authorized; for other external dirs, configure `AGYRS_WRITABLE_DIRS` or repeatable `--writable-dir <DIR>` (or `AGYRS_ALLOW_OUTSIDE_CWD=1` to bypass workspace `cwd` write checks; `--read-only-dir` / `AGYRS_READ_ONLY_DIRS` take precedence).
- Single-file edits without rename/delete, CAS `expected_rev`, strict syntax gate, or inline `verify` stay on built-in `edit_file` (`Edits[]`).
- Read target regions via `read_slices` / `agyrs read` and copy each file's `rev` into `expected_rev` (re-based automatically on unique hunks unless `strict_rev: true` / `--strict-rev` is set). For single-hunk edits, use flat shorthand `{ path, target, replacement, ... }` (mutually exclusive with `hunks`/`create`/`delete`/`patch`); for unified diffs pass `{ path, expected_rev, patch }`. Use `start_line`/`end_line` to narrow an exact replacement. A unique literal can move up to 50 lines when the window misses; set `strict_rev: true` to keep the window fixed. Remember `end_target` replaces a **whole-line** range and `insert: "before"|"after"` inserts **whole lines**.
- For a literal edit in a named function, include `symbol` on the hunk. Scope requires a declaration with provable whole boundary lines. If its boundaries overlap other code, use a unique literal anchor. A standard unified diff checks its declared counts. Use an explicit `@@ @@` hunk to omit counts and supply unique source context. A dry run reports the source revision and exported signature changes.

### 2. Dry-Run Diff & Syntax Gate (Mandatory for High-Risk Batches)
- For **`>=3` files**, **renames/deletes**, or **structural refactors**, preview first:
  - **MCP**: `apply_edits({ edits, dry_run: true, show_diff: true, syntax_check: "strict" })`
  - **CLI**: `agyrs apply --dry-run --show-diff --syntax-check strict --json-file patch.json`
- Confirm zero match failures, zero net-new Tree-sitter errors (`syntax_check` defaults to `"warn"` with delta filtering; `"strict"` blocks broken syntax), and clean rename targets.

### 3. Atomic CAS Commit (+ Fast Verify & Optional Rollback)
- Before a multi-step refactor, mark the current MCP/IPC session if you need to inspect or selectively roll back its edits. See `agyrs help checkpoint` for the journal budget.
- Commit coupled files in **one** transaction (`best_effort: false` default; set `best_effort: true` only for `>=3` independent files).
- With command execution enabled, attach one short, deterministic `verify`. Set `rollback_on_verify_fail: true` when a failed check should restore the files. Follow the returned `log_id` if output is clipped. Run longer checks separately.
- Select `verify_shell` (`bash`, `pwsh`, or `python`) for inline checks. When `job_wait` is available and rollback is disabled, `verify_foreground_wait_ms` can return a `job_id` before the hard `verify_timeout_ms`. Continue that job to obtain its verification result.
- With `-SkipShell`, `--profile code`, or a tool selection that disables command execution, omit `verify` and `verify_cwd` from `apply_edits`. After the edit commits, run the relevant check in the host shell.

### 4. Compact Red-Green Loop & Caller Self-Check
- Run the narrowest failing test (`agyrs verify --timeout 120 cargo test -p <crate> <test_name>`), fix exact `file:line`, and repeat until green.
- Watch for automatic post-edit `[api-impact: ...]` hints on exported signature changes/removals (silent on body-only edits). For signature changes or removals, use `agyrs diff-impact` to locate potential callers and verify affected behavior with the project's relevant tests.

## Failure Recovery & Red Flags

Read the edit receipt before retrying.

| Receipt | Next action |
| :--- | :--- |
| `[effects: none]` on failure | Fix the cause and retry. |
| `[effects: applied — edits committed; do NOT re-apply, fix forward]` | The files changed despite `Verify [FAIL]`. Inspect the failure, fix forward and rerun verification. |
| `[effects: unknown — inspect disk state before retrying]` | Inspect the files and Git diff before deciding what to do. |
| Partial `best_effort` batch | Use the applied and failed file lists. Correct and retry only the failed entries. |

- **CAS conflict**: Re-read the changed file from disk before retrying (or inspect stale-rev failures when `strict_rev: true`).
- **No shell patching**: Never use `sed`/`perl`/`python` one-liners when `apply_edits` / `agyrs apply` is available.
- **Windows encoding & quoting**: UTF-16 BOM and CRLF are preserved automatically; in CLI mode pass JSON via `--json-file` or single-quoted `<<'EOF'` heredoc.
