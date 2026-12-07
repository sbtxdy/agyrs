# agyrs Tool Routing Rules (Windows Code-Only Profile)

Use the single `agyrs` MCP service (`mcpServers.agyrs`, prefix `agyrs_agyrs`) with 5 code tools (eager: `batch_search`, `apply_edits`; lazy: `read_slices`, `checkpoint`, `quick_outline`), built-in `read_file`/`edit_file`/`write_file` for direct small-file ops, and the host shell for builds, tests, and git writes.

| Task | Preferred Tool | Routing Rule |
| :--- | :--- | :--- |
| Read `<=800` lines or known ranges | Built-in `read_file` | Read in parallel in full; avoid 200-line slicing |
| Explore unknown dirs or `>800`-line files | Lazy `quick_outline` → `read_slices` | Use slice revs as `expected_rev` |
| Run `>=2` text/regex/glob/read-only `git` queries | `batch_search` | Pack into 1 call; start wide scans with `summary`/`count` |
| Edit/create 1 file (no rename/CAS/syntax gate) | Built-in `edit_file` / `write_file` | Fast path (supports `Edits[]`) |
| Edit `>=2` files, rename/delete, or CAS/syntax gate | `apply_edits` | Atomic CAS + rollback (`best_effort: false`); prefer `syntax_check: "strict"`; omit `verify`/`verify_cwd` |
| Git diff impact or module deps/cycles | CLI `agyrs diff-impact` / `agyrs dep-graph` | `dep-graph` before refactors; `diff-impact` before review/handoff (reuses resident `--ipc` caches) |
| Builds, tests, git writes | Host shell | `-SkipShell` disables MCP shell tools and inline `apply_edits` `verify`/`verify_cwd`; standalone `agyrs verify` still works in the host shell |

## Core Guardrails

1. **Snapshot & cwd**: Read `SessionStart` snapshot before `ls`/`git status`. Pass Windows absolute `cwd` (omittable when all targets are absolute). Never claim exhaustive coverage on `[incomplete scan: ...]`.
2. **`apply_edits` safety**: Never call in read-only Plan Mode; writes stay inside `cwd` and authorized roots (`--writable-dir`, `AGYRS_WRITABLE_DIRS`, multi-root siblings, `AGYRS_ALLOW_OUTSIDE_CWD=1`). Check `[effects: ...]` before retrying (never re-apply `[effects: applied]`; on CAS conflict, `read_file` first). If nested arguments were corrupted, confirm no changes were applied, correct the arguments, and retry the whole batch with `apply_edits`. If effects are unclear, inspect disk and the same session’s `checkpoint` before retrying. For immediate undo of the latest transaction use `target: "last"`, or roll back to a pre-edit mark in that session.
3. **Host shell discipline**: Run all builds, tests, and git writes in the host shell; never pipe builds/tests through `| head`/`| tail`.
4. **Failure handoff**: Fix `file:line` errors via `read_file` + `apply_edits` (never `sed`/`perl`/`python`). On `EBUSY`/`EPERM`/`EACCES`, check holding processes before retrying.
5. **Playbooks**: Load on-demand skills (`agyrs-recon`, `agyrs-atomic-refactor`, `agyrs-cli`) for detailed workflows.
