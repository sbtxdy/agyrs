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

## Verification Checklist

Run the full L3 + E2E gate before opening a pull request (append `-Compact` for a single-line summary with per-step logs):

```powershell
pwsh -File scripts/check.ps1 l3 -WithE2e
```

For a quick feedback loop, `pwsh -File scripts/check.ps1 fast agyrs-edits -Compact` runs just the crate's unit tests (binary tests for bin-only crates). `l1 <crate>` adds `cargo check`; `l2 <crate>` runs lint, all crate tests, formatting and repository guards. Neither replaces the L3 delivery checks.

`check.ps1` and source builds in `sync-plugin.ps1` capture the Git SHA and dirty state before the first Cargo step. Clippy, tests and the release build share that snapshot, so a Git index refresh cannot invalidate those compiler inputs mid-run. Checks include untracked files; sync builds count only tracked changes. Explicit `AGYRS_BUILD_GIT_SHA` / `AGYRS_BUILD_GIT_DIRTY` overrides take precedence. Start another run after editing; plain Cargo builds still probe Git by default.

## Optional architecture experiments

Run `node tests/phase3-windows.mjs` after a release build for the watched three-window comparison. `node tests/phase3-shadow.mjs` requires rust-analyzer. On Linux, `node tests/phase3-linux.mjs --probe` requires the pinned Rust toolchain and offline dependencies.

The [Windows build experiment](scripts/phase3-build.md) uses `scripts/phase3-build.py` and records its [baseline](scripts/phase3-build-results.json) by Git revision. When changing the Windows APIs or build settings targeted by either source-copy experiment, update its exact-match checks and rerun it on its target platform. These experiments run separately from L3.

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
