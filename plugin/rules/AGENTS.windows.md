# agyrs (Windows)

Follow host rules. Respect permissions and protected directories. Never mutate in Plan Mode.
Check `SessionStart`. Pass absolute `cwd` where supported. Load agyrs skills on demand.
Copy `CLI:` verbatim into each `/swarm` brief.
On failure report disk state and diagnostics. A receipt alone means "root cause unknown". Check diff and baseline.

- `batch_search` groups queries. Check aliases. Reuse bodies and `rev`. Treat incomplete scans as partial.
- `analyze` action `task_context` maps tasks (`query`) or callers/tests (`symbol`).
- `quick_outline` fills gaps.
- `inspect` finds definitions.
- `trace` follows calls.
- `read_slices` batches gaps per `cwd`. Group `symbols` by file. Replay resume JSON in-session.
- `apply_edits` is atomic by default. Set `expected_rev` from `rev`. Check `[effects: ...]` before retry.
- `rename_symbol` writes unless `dry_run:true`.
- `code_actions` previews fixes.
- `checkpoint` marks baselines. Preview rollback.
- `changes` compares to a mark.
- `verify_delta` compares checks.
- `apply_edits` + `exec` support authorized `verify`.
- `exec` runs local commands. On `HOST_APPROVAL_REQUIRED` seek host `run_command` approval. Use host tools for services, remote or destructive work.
- `exec_batch` runs independent commands.
- `log_read` pages logs.
