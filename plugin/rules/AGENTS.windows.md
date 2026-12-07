# agyrs Tool Routing Rules (Windows Unified Bundle)

The single `agyrs` MCP service (`mcpServers.agyrs`) uses prefix `agyrs_agyrs`. Eager tools are `batch_search`, `apply_edits` and `exec`. Lazy tools are `read_slices`, `checkpoint`, `quick_outline`, `exec_batch`, `log_read`, `job_start`, `job_wait`, `job_list` and `job_kill`.

| Task | Preferred Tool | Routing Rule |
| :--- | :--- | :--- |
| Read `<=800` lines or known ranges | Built-in `read_file` | Read in parallel in full; avoid 200-line slicing |
| Explore unknown dirs or `>800`-line files | Lazy `quick_outline` → `read_slices` | Use slice revs as `expected_rev` |
| Run `>=2` text/regex/glob/read-only `git` queries | `batch_search` | Pack into 1 call; start wide scans with `summary`/`count` |
| Edit/create 1 file (no rename/CAS/syntax/verify gate) | Built-in `edit_file` / `write_file` | Fast path (supports `Edits[]`) |
| Edit `>=2` files, rename/delete, CAS/syntax gate, or `<15s` verify | `apply_edits` | Atomic CAS + rollback (`best_effort: false`); prefer `syntax_check: "strict"` |
| Git diff impact or module deps/cycles | CLI `agyrs diff-impact` / `agyrs dep-graph` | `dep-graph` before refactors; `diff-impact` before review/handoff (reuses resident `--ipc` caches) |
| Simple read-only `git`, `ANTIGRAVITY_*` host-token RPC, or high-risk remote/destructive ops | Built-in `run_command` | Keep `git push`, history rewrites, bulk deletes, global config edits, and host-token calls on host approval |
| Multi-step shell, local git commits, builds/tests, service readiness | `exec` / `exec_batch` | Chain with `&&` or batch 2–16 checks in lazy `exec_batch`; prefer host `run_command` for general async/daemon tasks (keep `job_start`/`job_wait` for `exec` handoff, port/text readiness, or WSL 2); page truncated logs via `log_read` |
| Host, WSL 2, port, or file-lock diagnostics | CLI `agyrs <cmd> --json` | `doctor`, `wsl-doctor`, `port-listeners <port>`, `file-locks <path>` |

## Core Guardrails

1. **Snapshot & cwd**: Read `SessionStart` snapshot before `ls`/`git status`. Pass Windows absolute `cwd` (omittable when all code targets are absolute). Never claim exhaustive coverage on `[incomplete scan: ...]`.
2. **`apply_edits` safety**: Never call in read-only Plan Mode; writes and `verify_cwd` stay inside `cwd` and authorized roots (`--writable-dir`, `AGYRS_WRITABLE_DIRS`, multi-root siblings, `AGYRS_ALLOW_OUTSIDE_CWD=1`). Check `[effects: ...]` before retrying (never re-apply `[effects: applied]`; on CAS conflict, `read_file` first). If nested arguments were corrupted, confirm no changes were applied, correct the arguments, and retry the whole batch with `apply_edits`. If effects are unclear, inspect disk and the same session’s `checkpoint` before retrying. For immediate undo of the latest transaction use `target: "last"`, or roll back to a pre-edit mark in that session.
3. **Verify & shell discipline**: Use `apply_edits(verify)` only for 1 deterministic `<15s` check (standalone checks: `agyrs verify`). Never pipe builds/tests through `| head`/`| tail`. On `exec` handoff pass `wait_ms: 120000` to `job_wait` (or host `run_command` async notification for `>120s` suites). Batch confirmed local `git commit`/`tag` into one call.
4. **Failure handoff**: Fix `file:line` errors via `read_file` + `apply_edits` (never `sed`/`perl`/`python`). On `EBUSY`/`EPERM`/`EACCES` run `agyrs file-locks <path> --json`; on `EADDRINUSE` run `agyrs port-listeners <port> --json`.
5. **Playbooks**: Load on-demand skills (`agyrs-recon`, `agyrs-atomic-refactor`, `agyrs-shell`, `agyrs-cli`) for detailed workflows.
