# agyrs Tool Routing Rules (Windows Unified Bundle)

Discover the active tools on `mcpServers.agyrs` (prefix `agyrs_agyrs`) through the session's `tools/list`. Apply the routes below when the tool is available.

| Task | Preferred Tool | Routing Rule |
| :--- | :--- | :--- |
| Need the entire file and know it is `<=800` lines | Built-in `read_file` | Read in parallel in full |
| Know the target line range | `read_slices` / ranged `read_file` | Read the requested lines directly |
| Explore unfamiliar directories, large files, or files of unknown length | `batch_search` / `quick_outline` → `read_slices` | Locate the symbol first; use slice revs as `expected_rev` |
| Run `>=2` text/regex/glob/read-only `git` queries | `batch_search` | Pack into 1 call; start wide scans with `summary`/`count` |
| Edit/create 1 file (no rename/CAS/syntax/verify gate) | Built-in `edit_file` / `write_file` | Fast path (supports `Edits[]`) |
| Edit `>=2` files, rename/delete, CAS/syntax gate, or `<15s` verify | `apply_edits` | Atomic CAS + rollback (`best_effort: false`); prefer `syntax_check: "strict"` |
| Git diff impact or module deps/cycles | CLI `agyrs diff-impact` / `agyrs dep-graph` | `dep-graph` before refactors; `diff-impact` before review/handoff (reuses resident `--ipc` caches) |
| Symbol refs, PageRank map, or module pack | CLI `agyrs refs` / `agyrs repo-map` / `agyrs pack` | `refs` for cross-file callers; `repo-map` for ranked skeletons; `pack` for budgeted module context (reuses `--ipc`) |
| Simple read-only `git`, `ANTIGRAVITY_*` host-token RPC, or high-risk remote/destructive ops | Built-in `run_command` | Keep `git push`, history rewrites, bulk deletes, global config edits, and host-token calls on host approval |
| Multi-step shell, local git commits, builds/tests, service readiness | `exec` / `exec_batch` | Chain dependent steps or batch independent checks; prefer host `run_command` for general async/daemon tasks (keep `job_start`/`job_wait` for `exec` handoff or port/text readiness); page truncated logs via `log_read` |
| Host, port, or file-lock diagnostics | CLI `agyrs <cmd> --json` | `doctor`, `port-listeners <port>`, `file-locks <path>` |

## Core Guardrails

1. **Snapshot & cwd**: Read `SessionStart` snapshot before `ls`/`git status` unless the user specifies otherwise. Pass Windows absolute `cwd` (omittable when all code targets are absolute). Never claim exhaustive coverage on `[incomplete scan: ...]`.
2. **`apply_edits` safety**: Never call in read-only Plan Mode; writes and `verify_cwd` stay inside `cwd` and authorized roots (see `agyrs-atomic-refactor` for external root flags). Check `[effects: ...]` before retrying (never re-apply `[effects: applied]`; on CAS conflict, `read_file` first). If arguments were corrupted, establish the disk state (and same-session `checkpoint` if unclear) before retrying; when no writes occurred, fix the arguments and retry the atomic batch. Undo the latest transaction via `checkpoint` `target: "last"` or roll back to a pre-edit mark.
3. **Verify & shell discipline**: Use `apply_edits(verify)` only for 1 deterministic `<15s` check (standalone checks: `agyrs verify`). Never pipe builds/tests through `| head`/`| tail`. On handoff, continue the original `job_id` with `job_wait`. Batch confirmed local `git commit`/`tag` into one call.
4. **Failure handoff**: Fix `file:line` errors via `read_file` + `apply_edits` (never `sed`/`perl`/`python`). On `EBUSY`/`EPERM`/`EACCES` run `agyrs file-locks <path> --json`; on `EADDRINUSE` run `agyrs port-listeners <port> --json`.
5. **Playbooks**: Load on-demand skills (`agyrs-recon`, `agyrs-atomic-refactor`, `agyrs-shell`, `agyrs-cli`) for detailed workflows.
