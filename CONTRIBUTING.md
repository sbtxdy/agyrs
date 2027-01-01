# Contributing to `agyrs`

Thank you for your interest in contributing to `agyrs`!

## Prerequisites

- **Rust**: `1.96+` (Edition 2024)
- **C toolchain**: MSVC C++ build tools for x64 and a Windows SDK for the bundled Tree-sitter grammars
- **Node.js 20+** for installation and routine checks. Use **Node.js 26** for the full L3 + E2E suite to match CI. [Preverification](docs/configuration.md#preverification) requires `--permission` and `--test-isolation=none`. Put a trusted external installation first on `PATH` so agyrs can pin the executable and its parent directories.
- **Git**: Required for `diff-impact`, `snapshot`, and `batch_search` (`type: "git"`) tests
- **Windows, PowerShell 7 and Git for Windows** for the check scripts and shell tests. Make Git Bash and Python 3 (the `python` command) available on `PATH` for the Windows E2E suite.

### Windows x64 builds

CI and releases use `x86_64-pc-windows-msvc`. Check the host with `rustc -vV`. With the default Cargo settings, `cargo build --locked --release -p agyrs-app` writes `target/release/agyrs.exe`. The release check verifies the x64 PE machine type and Rust target.

## Architecture & Verification Guards

Before making structural changes, read [`AGENTS.md`](AGENTS.md) and [`specs/NON_GOALS.md`](specs/NON_GOALS.md). Structural boundaries, dependency/lint lockstep, contract tests, and Turn-0 budgets are enforced automatically by `scripts/check.ps1` (shared between local checks and CI).

During the stabilization period, keep standalone MCP tools, shell emulation and low-level experiments at their current scope. Batch DAGs, interactive jobs and composite text waits are retired. Fixes, compatibility work, tests and simplification remain welcome. Follow the review criteria in [Non-Goals, section 4](specs/NON_GOALS.md) before changing the scope or status of an experiment.

## Verification Checklist

Run the full L3 + E2E gate before opening a pull request. Append `-Compact` for a short summary with per-step logs.

```powershell
pwsh -File scripts/check.ps1 l3 -WithE2e
```

For a quick feedback loop, `pwsh -File scripts/check.ps1 fast agyrs-edits -Compact` runs just the crate's unit tests (binary tests for bin-only crates). `l1 <crate>` adds `cargo check`. `l2 <crate>` runs lint, all crate tests, formatting and repository guards. Only `l3` accepts `-WithE2e`. CI installs `cargo-nextest`, `cargo-machete` and `cargo-deny` and adds `-StrictTools` to reject skipped dependency checks.

`check.ps1` and source builds in `sync-plugin.ps1` capture the Git SHA and dirty state before the first Cargo step. Clippy, tests and the release build share that snapshot, so a Git index refresh cannot invalidate those compiler inputs mid-run. Checks include untracked files; sync builds count only tracked changes. Explicit `AGYRS_BUILD_GIT_SHA` / `AGYRS_BUILD_GIT_DIRTY` overrides take precedence. Start another run after editing; plain Cargo builds still probe Git by default.

The L3 workflow check reports the original seven coding tasks and the terminal tasks separately. To replay it, set `AGYRS_UNIFIED_BIN` to the built executable and run `node tests/phase1-workflows.mjs`.

The L3 behavior check runs named Windows integration tests against the built executable. Run `node tests/behavior.mjs --bin target/release/agyrs.exe` for a JSON report with the candidate list, binary hash and individual test results. Missing, duplicate, skipped, pending or failing candidates fail the check.

- Add `--baseline path/to/previous/agyrs.exe` to compare case outcomes and the full `schema --manifest` output. The two binaries must have distinct hashes, both must pass and the manifests must match. A failure fixed in the current version still gives a nonzero exit. Inspect `changes` for the direction, `manifestChanges` for changed fields and each run's `errors` for incompatible manifests or missing evidence.
- Run `node tests/behavior.mjs --mutate` separately to check seven targeted Rust changes against a debug control built from the current checkout in a temporary directory. Each change must trip its designated assertion. Build errors, missing tests and unrelated failures fail the check. The temporary build is removed on exit.

For repairs in disposable snapshots, run `node tests/phase1-workflows.mjs --host-args`. Parse its JSON and pass the `agy` array to `agy --no-server --print` in place of `--mode` and `--settings`. Pass each element as one argument. These per-run flags allow 12 agyrs tools with the default plugin registration. The agyrs shell runs with the current user’s permissions.

With `AGYRS_UNIFIED_BIN` set, `node tests/phase1-history.mjs` runs six groups, including the five original queries in `repairQueries` against their parent snapshots. Use a checkout with full Git history, Node.js 26, `tar` on `PATH` and a populated Cargo cache. The external fixture uses `cargo metadata --locked --offline` and reads the cached source of `bytes` 1.12.2. Among the first three implementation results, `fileHitAt3` counts any location in a changed file and `hitAt3` requires the target function. This measures localization only.

## Live agent comparisons

Use a Windows machine with Node 22.13+ LTS, a local TypeScript language server, a release build (or set `AGYRS_UNIFIED_BIN`), and `agy` on PATH. Run `node --test "tests/agent/*.test.mjs"` to check the proxy, scoring and local LSP without model calls.

Sign in once from a separate PowerShell window with an empty Antigravity profile. Close that window after login.

```powershell
$env:USERPROFILE = Join-Path $env:LOCALAPPDATA agyrs-phase0-profile
New-Item -ItemType Directory -Force -Path $env:USERPROFILE | Out-Null
Set-Location $env:USERPROFILE
agy login
```

Both `run` and `resume` use live model quota. Use `--help` on any of the three scripts below to check arguments offline. Run one study at a time from the repository. The runner requires a new output directory for `run` and checks the isolated profile for plugins and MCP servers. Keep raw event logs local. They contain prompts, paths, tool results and session IDs. Store evidence and frozen executables outside disposable build caches such as an mbx-managed `target`.

```powershell
node tests/agent/benchmark.mjs run C:\bench\pairs 2 42
node tests/agent/benchmark.mjs report C:\bench\pairs
node tests/agent/benchmark.mjs run C:\bench\example 2 42 --example pack_context
node tests/agent/benchmark.mjs run C:\bench\files 2 42 --inventory callers
node tests/agent/benchmark.mjs run C:\bench\versions 2 42 --compare C:\bench\baseline.exe
node tests/agent/benchmark.mjs run C:\bench\preloaded 2 43 --compare C:\bench\baseline.exe --agy-eager
node tests/agent/benchmark.mjs run C:\bench\pack 2 42 --compare C:\bench\baseline.exe --task pack_context
```

Use `--compare` with a distinct baseline executable to compare two versions with the same four read-only tools and identical unguided prompts. This mode forwards each binary's MCP initialization instructions and missing-action diagnostics. Each round runs six sessions across `callers`, `eta` and `pack_context`. Select one with `--task` for two sessions per round. The runner records build information and SHA-256 for each executable. In `hosts.agy.comparison.byTask`, deltas are current (`full`) minus `baseline`. For `pack_context`, exposure requires a successful pack showing the seed and both dependency hops.

Add `--agy-eager` to request the subset of those four tools marked eager in both Antigravity manifests. The lists must agree. Replay verifies the workspace registration hash. Antigravity 1.6.4 omits direct MCP tools from its startup list. Check `directTools` in each row for actual direct calls. Both configurations use an isolated proxy and omit installed rules and hooks. Run one benchmark at a time per Antigravity profile. Before launch the runner clears only generated tool help and instructions in that profile’s `mcp/bench` directory. It rejects links and unexpected entries. Antigravity can read its generated `bench/instructions.md` as tool help when its recorded hash matches the handshake and the read reports the expected byte count.

The positional arguments after the directory are rounds and seed. The default study runs 12 fresh Antigravity sessions per round. The second round reverses the first round's shuffled order. The separate `--example` study runs two sessions per round, giving both arms the same invocation example for one of `task_context`, `pack_context`, `dedup` or `semantic_refs`. The `report` command replays saved events and the recorded ETA verdict offline, including historical two-host reports. Incomplete pairs or failed integrity checks give a nonzero exit. Inspect `report.json` for task outcomes even when collection succeeded.

Antigravity uses file tools with terminal commands excluded from both prompts to avoid interactive command approvals. Natural tasks compare native tools alone with access to four read-only agyrs tools through a temporary MCP server. All edits use native tools. The separate `--inventory` study supplies both groups with the same sorted file list for `callers` or `eta` to measure sensitivity to file discovery. Guided tasks remove one capability at a time. Check `exposed` for a successful natural MCP call or evidence that the target capability returned the requested material. A guided difference includes discovery and fallback costs.

Each successful task bears its share of all attempts, including failures. The proxy weights uncached input, cached input and output at 1, 0.1 and 5. Reasoning is included in output. `undiscountedCostPerSuccess` prices the same inputs without cache discounts. Provider caches can persist across sessions. Missing usage or zero successes leaves per-success costs null.

Read-only answers must match the expected JSON keys and values exactly. An Antigravity denial counts as a failed attempt even when the CLI reports success. Calls count observed operations. Retries count the next use of the same tool after a failure. Repeated bytes count trimmed fixture lines seen in more than one response and are unknown when native reads expose only metadata. Scope checks cover recorded paths and final file changes. Native commands can read files without reporting their paths.

### Comparing default and reduced MCP tool sets

Run `node tests/agent/benchmark.mjs run C:\bench\surface 2 42 --surface` for 50 live sessions. Replay with `node tests/agent/benchmark.mjs report C:\bench\surface`. Each round covers five tasks per group (caller lookup, API migration, BOM/CRLF edit, large configuration edit and build log diagnosis). Use the supplied fixtures in a trusted test environment. The Antigravity sandbox remains enabled. The agyrs MCP shell executes commands with the user's permissions outside that sandbox. The proxy checks workspace arguments but cannot confine shell commands. Antigravity passes `--mode auto --sandbox` with a matching MCP allow list. Personal permission settings stay unchanged.

| Group | Available agyrs tools alongside native tools |
| --- | --- |
| native | None |
| full | Host defaults from the binary manifest |
| exec | `exec` |
| search | `exec` and `batch_search` |
| core | Search group plus `read_slices` and `apply_edits` |

All groups get the same task prompts and may use the terminal. The isolated proxy forwards startup instructions, uses the host output settings, scrubs the shell environment and disables shared IPC and disk indexes. Installed rules, hooks and skills are excluded. Compare `hosts.agy.groups`. Check `byTask`, `approvalBlocks`, `blockedTrials`, `taskPasses` and `mcpSuccesses` alongside cost. `approvalBlocks` counts actions denied by Antigravity and agyrs `HOST_APPROVAL_REQUIRED` errors. A host can recover through native operations. Schema and instruction bytes are sums of the first observed catalog per trial. Actual prompt consumption depends on the host. Raw events stay local.

### Comparing tools on pinned source repositories

For the extended study, provide Git objects for TypeScript 5.9.3 and ripgrep 14.1.1. Use a new output directory and keep both clones outside this repository. The following commands use 108 live sessions. Replay works offline without the clones.

```powershell
git clone --no-checkout --depth 1 --branch v5.9.3 https://github.com/microsoft/TypeScript.git C:\bench\repos\ts
git clone --no-checkout --depth 1 --branch 14.1.1 https://github.com/BurntSushi/ripgrep.git C:\bench\repos\rg
node tests/agent/benchmark.mjs run C:\bench\real 2 42 --surface --repos C:\bench\repos
node tests/agent/benchmark.mjs report C:\bench\real
```

The study compares `native`, `full`, `exec`, `trio` (search, slices and edits), `analysis` (trio plus `analyze`) and `core` (trio plus `exec`). Compare each fourth tool against `trio` within the same task and round. Enabling `exec` also exposes `preverify`, `candidate_id`, `verify` and `rollback_on_verify_fail` on `apply_edits`. Both `trio` and `analysis` retain `strict_rev` but lack those execution-dependent parameters. The default five tasks remain in this study. Each repository adds a cross-file behavior question and a multi-file rename with same-name distractors. The agent may read and edit the source copy and must avoid builds and dependency installation. The runner reads pinned Git blobs, including all TypeScript `src` or ripgrep `crates` and `tests` files, plus selected root files. Replays verify repository file hashes against the original and the expected changes. Repeated-line bytes are unavailable for repository trials. Check that approval blocks and missing usage are zero before interpreting small differences.

Each group in `report.json` includes `byWorkload.repositories` and `byWorkload.fixtures`. Compare `mcpTrials` (sessions with at least one successful call per tool) with `mcpSuccesses` (total successful calls per tool). A failed task can still have successful calls. For repository edits the scorer checks every final file hash independently of the live `editPassed` display. The source copies have no Git metadata, so Git status and diff can fail.

If collection stops between completed trials and the original input check succeeded, repeat the original `--surface --repos` command with `resume` in place of `run`. Keep `--plugins` if the original study used it. Before continuing, the runner compares plans, host versions and fixture hashes, checks input receipts and requires consecutive trial directories containing `outcome.json`. It checks each trial's actual tool registration only when scoring the collected results. Run `report` offline first to catch missing files and registration errors before spending more quota. A partial study reports incomplete and exits nonzero.

The run loop and event scoring files may change between segments. Each continuation records its sources and offsets. Review their differences before comparing results. Replays count an identified Antigravity CLI print timeout with an exit code of 3 and verified token usage as a failed attempt. Missing events, process kills and unrelated failures still invalidate the comparison.

### Comparing plugin preload policies

Add `--plugins <stage>` to the repository study for 54 live sessions. Compare native tools alone, the previous five preloaded tools and the current four. Both plugin groups use the same engine, prompts and 15 enabled tools. Inspect `plan.surface`, `plan.plugins` and each row’s `tools`, `bench` and `directTools` entries.

Put a frozen release build named `agyrs.exe` in an otherwise empty staging directory outside the checkout. Use the dedicated signed-in Antigravity profile described above. Its `.gemini/config/plugins` directory must exist and be empty. Antigravity loads its staged routing rules, hooks and skills from a temporary copy in the benchmark profile. Only local tool help, rules and skill instructions are exempt from the external-read restriction. The CLI events do not expose the exact model-visible prompt.

The proxy records MCP calls and keeps the surface study's workspace, environment scrubbing and approval settings. Each plugin trial uses its own IPC and plugin data directories so hooks can reach the active MCP session. Replay checks the registration, full tool catalog, preload list and server PID evidence. Each row's `plugin.bound` indicates a hook receipt matching both the trial workspace and the server PID. `plugin.hookEdits` counts native edit transactions recorded by hooks. An absent receipt alone cannot establish that a hook never ran.

```powershell
$stage = 'C:\bench\plugins'
$env:AGYRS_UNIFIED_BIN = "$stage\agyrs.exe"  # frozen release build
& ./scripts/sync-plugin.ps1 -BinaryPath $env:AGYRS_UNIFIED_BIN -PluginDir "$stage\antigravity\agyrs"
node tests/agent/benchmark.mjs run C:\bench\plugin-study 2 42 --surface --repos C:\bench\repos --plugins $stage
node tests/agent/benchmark.mjs report C:\bench\plugin-study
```

### Running reading and resilience experiments

Prepare a frozen runner with **agy 1.6.7** and the staged plugin above. The baseline directory contains `agyrs.exe` and `antigravity/agyrs`. The preparation step checks the dedicated profile and writes `stage.json` and the runner to a new directory. The default `reading` selection includes repository tasks, so it requires both pinned clones under `--repos`. The example runs 54 live sessions over two rounds.

```powershell
$prepared = node tests/agent/experiment-stage.mjs prepare C:\bench\frozen --baseline $stage --agy-bin (Get-Command agy.exe).Source | ConvertFrom-Json
node $prepared.frozenRunner run C:\bench\reading --suite reading --stage $prepared.stage --repos C:\bench\repos
node tests/agent/experiment.mjs report C:\bench\reading
```

Use `--suite resilience` or `--suite probes` for the other live studies. Both use local fixtures and can omit `--repos`. Select specific tasks with comma-separated `--tasks` IDs. Omitting `--tasks` schedules the whole suite. An empty value is rejected.

Use the prepared `frozenRunner` for both live commands. To continue an experiment, repeat the original command with `resume` and the same `--stage` path. The original `inputs.json` and all consecutive `resume-N-inputs.json` receipts must confirm unchanged inputs. For offline replay, including archived suites, keep the original stage manifest at the path stored in `plan.stage` and run `node tests/agent/experiment.mjs report <directory>`.

## Updating documentation

Put new changes under `[Unreleased]` in `CHANGELOG.md`. The hygiene check compares the published history with the latest reachable release tag. Source archives and checkouts without tags use a saved digest of the history published in v5.0.0.

Keep both README quickstarts in sync. Aim for 150–200 lines and document host settings in the [configuration reference](docs/configuration.md). Hygiene warns about longer quickstarts, more tools or more Antigravity settings. Missing or duplicate settings and prefix budget violations fail the checks. The Rust tests parse CLI examples without executing them. When changing an analysis limit, update the domain constant and test the corresponding CLI help, MCP schema and runtime boundary together.

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
