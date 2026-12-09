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

For fast crate-scoped iteration during development, use `l1 <crate>` or `l2 <crate>`, e.g. `pwsh -File scripts/check.ps1 l2 agyrs-edits`.

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
