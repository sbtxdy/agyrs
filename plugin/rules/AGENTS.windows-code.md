# agyrs Tool Routing Rules (Windows Code-Only Profile)

Check the current `tools/list` on `mcpServers.agyrs` (prefix `agyrs_agyrs`). Use built-in tools for direct small-file operations and the host shell for builds, tests and authorized Git writes.

| Task | Preferred Tool | Routing Rule |
| :--- | :--- | :--- |
| Need the entire file and know it is `<=800` lines | Built-in `read_file` | Read in parallel in full |
| Know the target line range | `read_slices` / ranged `read_file` | Read the requested lines directly |
| Explore unfamiliar directories, large files, or files of unknown length | `batch_search` / `quick_outline` → `read_slices` | Locate the symbol first; use slice revs as `expected_rev` |
| Run `>=2` text/regex/glob/read-only `git` queries | `batch_search` | Pack into 1 call; start wide scans with `summary`/`count` |
| Edit/create 1 file (no rename/CAS/syntax gate) | Built-in `edit_file` / `write_file` | Fast path (supports `Edits[]`) |
| Edit `>=2` files, rename/delete, or CAS/syntax gate | `apply_edits` | Atomic CAS + rollback (`best_effort: false`); prefer `syntax_check: "strict"`; omit `verify`/`verify_cwd` |
| Git diff impact or module deps/cycles | CLI `agyrs diff-impact` / `agyrs dep-graph` | `dep-graph` before refactors; `diff-impact` before review/handoff (reuses resident `--ipc` caches) |
| Symbol refs, PageRank map, or module pack | CLI `agyrs refs` / `agyrs repo-map` / `agyrs pack` | `refs` for cross-file callers; `repo-map` for ranked skeletons; `pack` for budgeted module context (reuses `--ipc`) |
| Builds, tests, git writes | Host shell | `-SkipShell` disables MCP shell tools and inline `apply_edits` `verify`/`verify_cwd`; standalone `agyrs verify` still works in the host shell |

## Core Guardrails

1. **Snapshot & cwd**: Read `SessionStart` snapshot before `ls`/`git status` unless the user specifies otherwise. Pass Windows absolute `cwd` (omittable when all targets are absolute). Never claim exhaustive coverage on `[incomplete scan: ...]`.
2. **`apply_edits` safety**: Never call in read-only Plan Mode; writes stay inside `cwd` and authorized roots (see `agyrs-atomic-refactor` for external root flags). Check `[effects: ...]` before retrying (never re-apply `[effects: applied]`; on CAS conflict, `read_file` first). If arguments were corrupted, establish the disk state (and same-session `checkpoint` if unclear) before retrying; when no writes occurred, fix the arguments and retry the atomic batch. Undo the latest transaction via `checkpoint` `target: "last"` or roll back to a pre-edit mark.
3. **Host shell discipline**: Run all builds, tests, and git writes in the host shell; never pipe builds/tests through `| head`/`| tail`.
4. **Failure handoff**: Fix `file:line` errors via `read_file` + `apply_edits` (never `sed`/`perl`/`python`). On `EBUSY`/`EPERM`/`EACCES`, check holding processes before retrying.
5. **Playbooks**: Load on-demand skills (`agyrs-recon`, `agyrs-atomic-refactor`, `agyrs-cli`) for detailed workflows.
