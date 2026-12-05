# Contributing to `agyrs`

Thank you for your interest in contributing to `agyrs`!

## Prerequisites

- **Rust**: `1.96+` (Edition 2024)
- **C toolchain**: Required to compile the bundled Tree-sitter C grammars
- **Node.js**: `20+` (for the zero-dependency E2E black-box test suites in `tests/`)
- **Git**: Required for `diff_impact`, `snapshot`, and `batch_search` (`type: "git"`) tests
- **Windows + Git for Windows** (for `agyrs-shell` tests; optional WSL 2 for full WSL E2E coverage, or set `AGYRS_SHELL_SKIP_WSL_TESTS=1`)

## Architecture & Verification Guards

Before making structural changes, read [`AGENTS.md`](AGENTS.md) and [`specs/NON_GOALS.md`](specs/NON_GOALS.md). Hard structural boundaries (dependency isolation, `unsafe_code = "forbid"`, zero production `#[allow(...)]`, `FreeConsole`/`AttachConsole` isolation, 7-tier `agyrs-shell` DAG, file size caps, UTF-8/LF, version lockstep, and Schema budgets) are enforced automatically by `node scripts/check-hygiene.mjs`, `cargo test -p agyrs-shell --test architecture --test contract_snapshot`, and `node scripts/prefix-budget.mjs`.

## Verification Checklist

Run the full L3 gate (hygiene, formatting, Clippy, workspace/contract tests, release build, Turn-0 prefix budget, and E2E black-box suites) before opening a pull request:

```bash
pwsh -File scripts/check.ps1 l3 -WithE2e   # Windows
bash scripts/check.sh l3 --e2e            # macOS / Linux
```

For fast crate-scoped iteration during development, use `l1 <crate>` (`cargo check` + unit tests) or `l2 <crate>` (Clippy + all crate tests + `rustfmt` + hygiene), e.g. `pwsh -File scripts/check.ps1 l2 agyrs-edits` or `bash scripts/check.sh l2 agyrs-edits`.

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
