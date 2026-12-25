# Contributing to `agyrs`

Thank you for your interest in contributing to `agyrs`!

## Prerequisites

- **Rust**: `1.96+` (Edition 2024)
- **C toolchain**: Required to compile the bundled Tree-sitter C grammars
- **Node.js**: `20+` (CI runs `22`, for the zero-dependency E2E black-box test suites in `tests/`)
- **Git**: Required for `diff-impact`, `snapshot`, and `batch_search` (`type: "git"`) tests
- **Windows + Git for Windows** (for `agyrs-shell` tests)

## Architecture & Verification Guards

Before making structural changes, read [`AGENTS.md`](AGENTS.md) and [`specs/NON_GOALS.md`](specs/NON_GOALS.md). Structural boundaries, dependency/lint lockstep, contract tests, and Turn-0 budgets are enforced automatically by `scripts/check.ps1` (shared between local checks and CI).

During the stabilization period, keep standalone MCP tools, shell emulation and low-level experiments at their current scope. Batch DAGs, interactive jobs and composite text waits are retired. Fixes, compatibility work, tests and simplification remain welcome. Follow the review criteria in [Non-Goals, section 4](specs/NON_GOALS.md) before changing the scope or status of an experiment.

## Verification Checklist

Run the full L3 + E2E gate before opening a pull request (append `-Compact` for a single-line summary with per-step logs):

```powershell
pwsh -File scripts/check.ps1 l3 -WithE2e
```

For a quick feedback loop, `pwsh -File scripts/check.ps1 fast agyrs-edits -Compact` runs just the crate's unit tests (binary tests for bin-only crates). `l1 <crate>` adds `cargo check`; `l2 <crate>` runs lint, all crate tests, formatting and repository guards. Neither replaces the L3 delivery checks.

`check.ps1` and source builds in `sync-plugin.ps1` capture the Git SHA and dirty state before the first Cargo step. Clippy, tests and the release build share that snapshot, so a Git index refresh cannot invalidate those compiler inputs mid-run. Checks include untracked files; sync builds count only tracked changes. Explicit `AGYRS_BUILD_GIT_SHA` / `AGYRS_BUILD_GIT_DIRTY` overrides take precedence. Start another run after editing; plain Cargo builds still probe Git by default.

The L3 workflow check reports the original seven coding tasks and the terminal tasks separately. To replay it, set `AGYRS_UNIFIED_BIN` to the built executable and run `node tests/phase1-workflows.mjs`.

The L3 behavior check runs named Windows integration tests against the built executable. Run `node tests/behavior.mjs --bin target/release/agyrs.exe` for a JSON report with the candidate list, binary hash and individual test results. Missing, duplicate, skipped, pending or failing candidates fail the check.

- Add `--baseline path/to/previous/agyrs.exe` to compare case outcomes and the full `schema --manifest` output. The two binaries must have distinct hashes, both must pass and the manifests must match. A failure fixed in the current version still gives a nonzero exit. Inspect `changes` for the direction, `manifestChanges` for changed fields and each run's `errors` for incompatible manifests or missing evidence.
- Run `node tests/behavior.mjs --mutate` separately to check seven targeted Rust changes against a debug control built from the current checkout in a temporary directory. Each change must trip its designated assertion. Build errors, missing tests and unrelated failures fail the check. The temporary build is removed on exit.

For paired repairs in disposable snapshots, run `node tests/phase1-workflows.mjs --host-args`. Parse its JSON and pass the `codex` array to `codex exec` in place of the previous `--sandbox` options, or the `agy` array to `agy --no-server --print` in place of `--mode` and `--settings`. Pass each element as one argument. These per-run flags allow the same 12 agyrs tools with the default plugin registrations. The agyrs shell runs with the current user's permissions.

With `AGYRS_UNIFIED_BIN` set, `node tests/phase1-history.mjs` replays the five original queries as `repairQueries` against their parent snapshots. Among the first three implementation results, `fileHitAt3` counts any location in a changed file and `hitAt3` requires the target function. This measures localization only.

## Updating documentation

Put new changes under `[Unreleased]` in `CHANGELOG.md`. The hygiene check compares the published history with the latest reachable release tag. Source archives and checkouts without tags use a saved digest of the history published in v5.0.0.

Keep both README quickstarts in sync. Aim for 150–200 lines and document host settings in the [configuration reference](docs/configuration.md). Hygiene warns about longer quickstarts, more tools or more Codex overrides. Missing or duplicate settings and prefix budget violations fail the checks. The Rust tests parse CLI examples without executing them. When changing an analysis limit, update the domain constant and test the corresponding CLI help, MCP schema and runtime boundary together.

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
