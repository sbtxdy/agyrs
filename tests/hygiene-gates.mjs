import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  checkAnalyzeActionLockstep,
  parseAnalyzeActions,
  checkAppBoolEnvLockstep,
  checkCliOnlyToolsLockstep,
  checkCodexAndHostProfilesLockstep,
  checkCrateDependencyBoundaries,
  checkDocDriftPatterns,
  checkEmbeddedHelpAndSchemaDocs,
  checkForbiddenPlanArchiveDirs,
  checkIpcAndWriteToolsLockstep,
  checkOrphanDocsAndSpecs,
  checkRetiredShellCliDocs,
  checkRootMarkdownAllowlist,
  checkWin32LintsLockstep,
  checkWorkspaceLibPubExports,
  extractCrateTargets,
  extractProdEntries,
  findAbsPathTestPathViolations,
  findProdAllowViolations,
  findProdExpectViolations,
  findProdUnwraps,
  findUnreviewedSpawnLoops,
  getManagedDocFiles,
  loadCargoMetadataDeps,
} from "../scripts/check-hygiene.mjs";
import { buildRegistrationEnv } from "../scripts/child-env.mjs";
import { buildIsolatedEnv } from "./sandbox-env.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

test("spawn hygiene requires recovery or a reviewed lifetime for each background loop", () => {
  const raw = [
    "fn run_proxy() {",
    "  tokio::spawn(async move { /* while */ single().await });",
    "  tokio::spawn(async move { while read().await {} });",
    "  std::thread::spawn(move || worker_loop());",
    "}",
  ].join("\n");
  const entries = extractProdEntries(raw);
  assert.deepEqual(findUnreviewedSpawnLoops("other.rs", entries), [3, 4]);
  assert.deepEqual(findUnreviewedSpawnLoops("crates/agyrs-app/src/supervisor/mod.rs", entries), [4]);
});
test("the hygiene CLI runs through a directory junction", t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-hygiene-link-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const link = path.join(dir, "repo");
  fs.symlinkSync(REPO_ROOT, link, "junction");
  const stdout = execFileSync(process.execPath, [path.join(link, "scripts", "check-hygiene.mjs")], {
    cwd: link, encoding: "utf8",
  });
  assert.match(stdout, /^agyrs hygiene check PASSED \(crates=[1-9]\d*,/m);
});

test("required Node steps reject skipped-only or missing summaries and report partial skips", t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-check-step-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  fs.mkdirSync(path.join(dir, "scripts"));
  fs.mkdirSync(path.join(dir, "tests"));
  const runner = path.join(dir, "scripts", "check.ps1");
  fs.copyFileSync(path.join(REPO_ROOT, "scripts", "check.ps1"), runner);
  fs.copyFileSync(path.join(REPO_ROOT, "scripts", "build-snapshot.ps1"), path.join(dir, "scripts", "build-snapshot.ps1"));
  fs.copyFileSync(path.join(REPO_ROOT, "scripts", "test-guards.ps1"), path.join(dir, "scripts", "test-guards.ps1"));
  fs.writeFileSync(path.join(dir, "scripts", "check-hygiene.mjs"), 'console.log("fixture hygiene")');
  const suite = path.join(dir, "tests", "hygiene-gates.mjs");
  fs.writeFileSync(suite, 'import test from "node:test";\ntest.skip("optional", () => {});\n');

  const env = { ...process.env, TEMP: dir, TMP: dir, TMPDIR: dir };
  delete env.NODE_TEST_CONTEXT; // Start an independent test runner inside check.ps1.
  function check(args, expectedStatus, message) {
    const run = spawnSync("pwsh", ["-NoProfile", ...args], { cwd: dir, env, encoding: "utf8" });
    if (run.error) throw run.error;
    const output = run.stdout + run.stderr;
    assert.equal(run.status, expectedStatus, output);
    assert.match(output, message);
  }
  for (const mode of [[], ["-Compact"]]) {
    check(["-File", runner, "hygiene", ...mode], 4, /passed 0 Node tests/);
  }
  fs.appendFileSync(suite, 'test("required", () => {});\n');
  check(["-File", runner, "hygiene", "-Compact"], 0, /SKIPPED: Offline hygiene gate self-tests: 1 skipped/);

  const placeholder = '1..0\n# Subtest: tests/empty.mjs\nok 1 - tests/empty.mjs';
  for (const [report, status, message] of [
    [`${placeholder}\n1..1\n# tests 1\n# pass 1\n# fail 0`, 4, /passed 0 Node tests/],
    [`${placeholder}\n# Subtest: real\nok 2 - real\n1..2\n# tests 2\n# pass 2\n# fail 0`, 0, /PASS check.ps1/],
    [`${placeholder}\n1..1\n# tests 1\n# pass 1\n# fail 0\n# Subtest: real\nok 1 - real\n1..1\n# tests 1\n# pass 1\n# fail 0`, 0, /PASS check.ps1/],
    ['# tests 2\n# pass 1\n# fail 1', 4, /reported failed Node tests/],
  ]) {
    check(["-Command", `function node { '${report}'; $global:LASTEXITCODE = 0 }; & ./scripts/check.ps1 hygiene -Compact; exit $LASTEXITCODE`], status, message);
  }

  // Simulate a successful native command which writes no reporter output.
  check(["-Command", "function node { $global:LASTEXITCODE = 0 }; & ./scripts/check.ps1 hygiene -Compact; exit $LASTEXITCODE"],
    4, /missing the Node TAP pass count/);

  // Non-Node step [SKIP] lines must surface in SKIPPED notes rather than passing silently.
  fs.writeFileSync(
    path.join(dir, "scripts", "check-hygiene.mjs"),
    'console.log("    [SKIP] env_dependent_test: missing host tool\\nfixture hygiene");'
  );
  check(["-File", runner, "hygiene", "-Compact"], 0, /SKIPPED: .*Repository hygiene & boundary guard: 1 env-skipped \(\[SKIP\]\)/);

  check(["-Command", `
    $env:AGYRS_BUILD_GIT_SHA = $null
    $env:AGYRS_BUILD_GIT_DIRTY = $null
    $env:AGYRS_HOST_PROFILE = 'codex'
    $env:AGYRS_MAX_INLINE_BYTES = '32768'
    $env:AGYRS_SHELL_DEFAULT_PREVIEW_BYTES = '4096'
    function git {
      if ($args[0] -ne '--no-optional-locks') { throw 'unexpected Git write' }
      if ($args -contains '--untracked-files=no') { throw 'check must include untracked files' }
      if ($args -contains 'rev-parse') { 'abcd1234abcd' } else { ' M fixture' }
      $global:LASTEXITCODE = 0
    }
    function cargo-nextest {}
    function cargo {
      if ($args[0] -ne 'nextest' -or $env:AGYRS_BUILD_GIT_SHA -ne 'abcd1234abcd' -or $env:AGYRS_BUILD_GIT_DIRTY -ne 'true') { throw 'incorrect snapshot or extra build' }
      if ($env:AGYRS_HOST_PROFILE -or $env:AGYRS_MAX_INLINE_BYTES -or $env:AGYRS_SHELL_DEFAULT_PREVIEW_BYTES) { throw 'inherited test budget' }
      'Summary [ 0.01s] 1 test run: 1 passed, 0 skipped'
      $global:LASTEXITCODE = 0
    }
    & ./scripts/check.ps1 fast fake-crate -Compact
    if ($null -ne $env:AGYRS_BUILD_GIT_SHA -or $null -ne $env:AGYRS_BUILD_GIT_DIRTY) { throw 'snapshot leaked' }
    if ($env:AGYRS_HOST_PROFILE -ne 'codex' -or $env:AGYRS_MAX_INLINE_BYTES -ne '32768' -or $env:AGYRS_SHELL_DEFAULT_PREVIEW_BYTES -ne '4096') { throw 'host settings lost' }
    exit $LASTEXITCODE
  `], 0, /PASS check\.ps1 fast\(fake-crate\) \(1 steps,/);

  // Singular `1 test run:` nextest summary must report partial skips when passing,
  // handle ANSI-colored output (CARGO_TERM_COLOR=always) and `passed (1 slow)` suffixes,
  // and reject zero-passing, zero-run, or missing-summary Rust test outputs.
  check([
    "-Command",
    "function cargo-nextest {}; function cargo { if ($args[0] -eq 'nextest') { Write-Output 'Summary [ 0.01s] 1 test run: 1 passed, 1 skipped' }; $global:LASTEXITCODE = 0 }; & ./scripts/check.ps1 l1 fake-crate -Compact; exit $LASTEXITCODE"
  ], 0, /SKIPPED: .*L1 fast unit tests \(fake-crate\): 1 skipped/);
  check([
    "-Command",
    "function cargo-nextest {}; function cargo { if ($args[0] -eq 'nextest') { $e = [char]27; Write-Output \"${e}[1mSummary${e}[0m [ 2.100s] ${e}[1m5${e}[0m tests run: ${e}[1m5${e}[0m ${e}[32;1mpassed${e}[0m (${e}[1m1${e}[0m ${e}[33;1mslow${e}[0m), ${e}[1m0${e}[0m ${e}[33;1mskipped${e}[0m\" }; $global:LASTEXITCODE = 0 }; & ./scripts/check.ps1 l1 fake-crate -Compact; exit $LASTEXITCODE"
  ], 0, /PASS check\.ps1 l1\(fake-crate\)/);
  check([
    "-Command",
    "function cargo-nextest {}; function cargo { if ($args[0] -eq 'nextest') { Write-Output 'Summary [ 0.01s] 1 test run: 0 passed, 1 skipped' }; $global:LASTEXITCODE = 0 }; & ./scripts/check.ps1 l1 fake-crate -Compact; exit $LASTEXITCODE"
  ], 4, /executed 0 passing nextest tests/);
  check([
    "-Command",
    "function cargo-nextest {}; function cargo { if ($args[0] -eq 'nextest') { Write-Output 'Summary [ 0.01s] 0 tests run: 0 passed, 0 skipped' }; $global:LASTEXITCODE = 0 }; & ./scripts/check.ps1 l1 fake-crate -Compact; exit $LASTEXITCODE"
  ], 4, /executed 0 passing nextest tests/);
  check([
    "-Command",
    "function cargo-nextest {}; function cargo { $global:LASTEXITCODE = 0 }; & ./scripts/check.ps1 l1 fake-crate -Compact; exit $LASTEXITCODE"
  ], 4, /missing Rust test summary/);
  check(["-Command", `
    function cargo-nextest {}
    function cargo {
      '    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
      $global:LASTEXITCODE = 0
    }
    & ./scripts/check.ps1 fast fake-crate -Compact
    exit $LASTEXITCODE
  `], 4, /missing Rust test summary/);
});

test("plugin sync checks Rust summaries, isolates host settings and restores its Git snapshot", t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-sync-snapshot-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  fs.mkdirSync(path.join(dir, "scripts"));
  fs.mkdirSync(path.join(dir, "plugin"));
  for (const file of ["Cargo.toml", "plugin/mcp_config.template.json", "scripts/sync-plugin.ps1", "scripts/build-snapshot.ps1", "scripts/test-guards.ps1"]) {
    fs.copyFileSync(path.join(REPO_ROOT, file), path.join(dir, file));
  }
  const run = spawnSync("pwsh", ["-NoProfile", "-Command", `
    $ErrorActionPreference = 'Stop'
    $env:AGYRS_BUILD_GIT_SHA = $null
    $env:AGYRS_BUILD_GIT_DIRTY = $null
    $env:AGYRS_MAX_INLINE_BYTES = '32768'
    function git {
      if ($args[0] -ne '--no-optional-locks') { throw 'Git may update the index' }
      $global:LASTEXITCODE = 0
      if ($args -contains 'rev-parse') { $calls.Add('sha'); return 'abcd1234abcd' }
      if ($args -notcontains 'status' -or $args -notcontains '--untracked-files=no') { throw 'unexpected status' }
      $calls.Add('dirty')
    }
    function cargo-nextest {}
    function cargo {
      $calls.Add($args[0])
      if ($env:AGYRS_BUILD_GIT_SHA -ne $expectedSha -or $env:AGYRS_BUILD_GIT_DIRTY -ne $expectedDirty) {
        throw "missing or changed snapshot at $($args[0])"
      }
      if ($args[0] -in @('test', 'nextest')) {
        if ($env:AGYRS_MAX_INLINE_BYTES) { throw 'inherited test budget' }
        $summary
      }
      $global:LASTEXITCODE = if ($args[0] -eq $failAt) { 17 } else { 0 }
    }
    function Test-Sync($failAt, $expectedSha, $expectedDirty, $expectedCalls, [switch]$SkipChecks,
        [string[]]$summary = @('Summary [ 0.01s] 1 test run: 1 passed, 2 skipped'), [string]$reject) {
      $calls = [Collections.Generic.List[string]]::new()
      $beforeSha = $env:AGYRS_BUILD_GIT_SHA
      $beforeDirty = $env:AGYRS_BUILD_GIT_DIRTY
      try {
        & ./scripts/sync-plugin.ps1 -HostTarget Antigravity -PluginDir ./out -SkipChecks:$SkipChecks -NoReload
        throw 'unexpected installation'
      } catch {
        $expectedError = if ($reject) { "*$reject*" } elseif ($failAt) { "Step failed (17): cargo $failAt*" } else { 'Expected release binary not found:*' }
        if ($_.Exception.Message -notlike $expectedError) { throw }
      }
      if (($calls -join ',') -ne $expectedCalls) { throw "unexpected calls: $calls" }
      if ($beforeSha -cne $env:AGYRS_BUILD_GIT_SHA -or $beforeDirty -cne $env:AGYRS_BUILD_GIT_DIRTY) { throw 'snapshot leaked' }
      if ($env:AGYRS_MAX_INLINE_BYTES -ne '32768') { throw 'host budget lost' }
    }
    Test-Sync '' 'abcd1234abcd' 'false' 'sha,dirty,clippy,nextest,build'
    Test-Sync 'nextest' 'abcd1234abcd' 'false' 'sha,dirty,clippy,nextest'
    Test-Sync '' 'abcd1234abcd' 'false' 'sha,dirty,clippy,nextest' -summary @() -reject 'missing Rust test summary'
    Test-Sync '' 'abcd1234abcd' 'false' 'sha,dirty,clippy,nextest' -summary '    test result: ok. 1 passed; 0 failed; 0 ignored;' -reject 'missing Rust test summary'
    Test-Sync '' 'abcd1234abcd' 'false' 'sha,dirty,clippy,nextest' -summary 'Summary [ 0.01s] 0 tests run: 0 passed, 0 skipped' -reject '0 passing nextest tests'
    Test-Sync '' 'abcd1234abcd' 'false' 'sha,dirty,clippy,nextest' -summary 'Summary [ 0.01s] 1 test run: 0 passed, 1 skipped' -reject '0 passing nextest tests'
    function Get-Command($Name) {
      if ($Name -ne 'cargo-nextest') { Microsoft.PowerShell.Core\\Get-Command -Name $Name -ErrorAction SilentlyContinue }
    }
    $ignored = 'test result: ok. 0 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out'
    $passed = 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
    Test-Sync '' 'abcd1234abcd' 'false' 'sha,dirty,clippy,test' -summary $ignored -reject '0 passing cargo tests'
    Test-Sync '' 'abcd1234abcd' 'false' 'sha,dirty,clippy,test,build' -summary @($ignored, $passed)
    Test-Sync '' 'abcd1234abcd' 'false' 'sha,dirty,build' -SkipChecks
    $env:AGYRS_BUILD_GIT_SHA = 'custom-sha'
    $env:AGYRS_BUILD_GIT_DIRTY = 'yes'
    Test-Sync '' 'custom-sha' 'yes' 'build' -SkipChecks
    exit 0
  `], { cwd: dir, env: buildIsolatedEnv(path.join(dir, "state")), encoding: "utf8" });
  if (run.error) throw run.error;
  assert.equal(run.status, 0, run.stdout + run.stderr);
  assert.match(run.stdout, /SKIPPED: .*2 skipped/);
  assert.match(run.stdout, /SKIPPED: .*3 ignored/);
});

test("plugin sync isolates Antigravity discovery and counts only confirmed reload replies", { skip: process.platform !== "win32" }, t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-sync-routing-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const env = buildIsolatedEnv(dir, {
    AGYRS_HOST_PROFILE: "codex", AGYRS_IPC_TOKEN: "fixture", AGYRS_IPC_ENDPOINT: "fixture",
    CODEX_THREAD_ID: "fixture", AGYRS_SESSION_ID: "fixture", AGYRS_TEST_NODE: process.execPath,
  });
  const run = spawnSync("pwsh", ["-NoProfile", "-NonInteractive", "-Command", String.raw`
    $ErrorActionPreference = 'Stop'
    $target = Join-Path $env:LOCALAPPDATA '中文 plugin'
    . ./scripts/sync-plugin.ps1 -HostTarget Antigravity -PluginDir $target -SkipChecks -NoReload -DryRun
    $keys = @('AGYRS_HOST_PROFILE','AGYRS_IPC_DIR','AGYRS_PLUGIN_DATA','PLUGIN_DATA',
              'AGYRS_IPC_TOKEN','AGYRS_IPC_ENDPOINT','CODEX_THREAD_ID','AGYRS_SESSION_ID')
    $probe = @('-e','console.log(JSON.stringify(process.argv.slice(1).map(k=>process.env[k])))') + $keys
    $default = Invoke-PluginEngine $env:AGYRS_TEST_NODE $probe 'antigravity' $null
    if ($default.Stdout -cne '["antigravity",null,null,null,null,null,null,null]') { throw 'inherited Codex context' }
    $configured = [pscustomobject]@{ AGYRS_HOST_PROFILE='generic'; agyrs_ipc_dir='中文 ipc'; AGYRS_PLUGIN_DATA='private' }
    $custom = Invoke-PluginEngine $env:AGYRS_TEST_NODE $probe 'antigravity' $configured
    if ($custom.Stdout -cne '["generic","中文 ipc","private",null,null,null,null,null]') { throw 'lost explicit config' }
    if ($env:AGYRS_HOST_PROFILE -cne 'codex' -or $env:AGYRS_IPC_TOKEN -cne 'fixture') { throw 'leaked environment' }
    function Invoke-PluginEngine($Image, $Arguments, $HostProfile, $ServerEnv) {
        if ($Arguments[0] -ne 'reload' -or $Arguments[2] -ne $target -or $HostProfile -ne 'antigravity' -or
            $ServerEnv -ne $configured -or $Arguments -notcontains '--json') { throw 'wrong target' }
        if ($preview -ne ($Arguments -contains '--status') -or $preview -eq ($Arguments -contains '--expected-sha256')) {
            throw 'incorrect status/reload arguments'
        }
        [pscustomobject]@{ ExitCode=$code; Stdout=$json }
    }
    $NoReload = $false
    $preview = $true
    $code = 0
    $json = '{"matched":1,"results":[{"ok":true,"reload_pending":true}]}'
    Show-AntigravityReload 'stub' $configured -StatusOnly
    $preview = $false
    $code = 1
    $json = '{"matched":4,"results":[{"ok":true,"status":"reloaded"},{"ok":true,"status":"unchanged"},{"ok":true,"status":"deferred"},{"ok":false,"status":"failed"}]}'
    Show-AntigravityReload 'stub' $configured -ExpectedSha 'fixture'
    $json = 'bad json'
    Show-AntigravityReload 'stub' $configured -ExpectedSha 'fixture'
    if (Test-Path -LiteralPath $target) { throw 'dry run created a plugin' }
  `], { cwd: REPO_ROOT, encoding: "utf8", env, timeout: 15_000 });
  assert.equal(run.status, 0, run.stderr);
  assert.match(run.stdout, /Reload status only: pending 1, failed 0/);
  assert.match(run.stdout, /active sessions: at least 3 \(matched 4/);
  assert.match(run.stdout, /switched 1, unchanged 1, deferred 1, failed 1/);
  assert.match(run.stdout, /Hot-reload reported failures/);
  assert.match(run.stdout, /reload state unknown/);
  assert.doesNotMatch(run.stdout, /completed cleanly|wrong target|incorrect status/);
});

test("Inspect-StepSummary enforces RequirePattern when present", t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-require-pat-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const log = path.join(dir, "step.log");
  fs.writeFileSync(log, "some unrelated output\n", "utf8");
  const psLines = fs.readFileSync(path.join(REPO_ROOT, "scripts", "check.ps1"), "utf8").split(/\r?\n/);
  const start = psLines.findIndex(l => l.startsWith("function Inspect-StepSummary"));
  const end = psLines.findIndex((l, i) => i > start && l === "}");
  const helper = fs.readFileSync(path.join(REPO_ROOT, "scripts", "test-guards.ps1"), "utf8") + "\n" + psLines.slice(start, end + 1).join("\n");
  const script = `${helper}\n$SkippedNotes = [System.Collections.Generic.List[string]]::new()\nInspect-StepSummary -Label 'S1-S12' -LogFile '${log.replace(/'/g, "''")}' -RequirePattern '(?m)^PASS:\\s+all\\s+\\d+'\n`;
  const failRun = spawnSync("pwsh", ["-NoProfile", "-Command", script], { encoding: "utf8" });
  assert.equal(failRun.status, 4, failRun.stdout + failRun.stderr);
  assert.match(failRun.stderr, /missing required output pattern/);

  fs.writeFileSync(log, "PASS: all 12 self-contained black-box scenarios succeeded in 1.2s\n", "utf8");
  const okRun = spawnSync("pwsh", ["-NoProfile", "-Command", script], { encoding: "utf8" });
  assert.equal(okRun.status, 0, okRun.stdout + okRun.stderr);
});

test("Windows child processes see isolated IPC and state settings regardless of inherited casing", {
  skip: process.platform !== "win32",
}, t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-child-env-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const host = {
    SystemRoot: process.env.SystemRoot, Agyrs_Ipc_Endpoint: "host", agyrs_ipc_token: "host",
    LocalAppData: "host", xdg_state_home: "host", Agyrs_Ipc_Dir: "host",
    Agyrs_Plugin_Data: "host", plugin_data: "host",
    Agyrs_Host_Profile: "codex", agyrs_max_inline_bytes: "32768", AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: "4096",
  };
  function readChildEnv(env, keys) {
    const script = "console.log(JSON.stringify(process.argv.slice(1).map(k => process.env[k])))";
    return JSON.parse(execFileSync(process.execPath, ["-e", script, ...keys], { env, encoding: "utf8" }));
  }
  const credentials = ["AGYRS_IPC_ENDPOINT", "AGYRS_IPC_TOKEN"];
  const budgets = ["AGYRS_HOST_PROFILE", "AGYRS_MAX_INLINE_BYTES", "AGYRS_SHELL_DEFAULT_PREVIEW_BYTES"];
  assert.deepEqual(readChildEnv(buildIsolatedEnv(dir, {}, host), budgets), [null, null, null]);
  assert.deepEqual(readChildEnv(buildIsolatedEnv(dir, { AGYRS_HOST_PROFILE: "antigravity", AGYRS_MAX_INLINE_BYTES: "8192" }, host), budgets),
    ["antigravity", "8192", null]);
  assert.deepEqual(readChildEnv(buildIsolatedEnv(dir, {}, host),
    [...credentials, "LOCALAPPDATA", "XDG_STATE_HOME", "AGYRS_IPC_DIR", "AGYRS_PLUGIN_DATA", "PLUGIN_DATA"]),
    [null, null, dir, dir, path.join(dir, "ipc"), path.join(dir, "plugin-data"), path.join(dir, "plugin-data")]);
  const explicit = { agyrs_ipc_endpoint: "test-endpoint", AGYRS_IPC_TOKEN: "test-token", localappdata: null };
  assert.deepEqual(readChildEnv(buildIsolatedEnv(dir, explicit, host), [...credentials, "LOCALAPPDATA"]),
    ["test-endpoint", "test-token", null]);

  const server = { AGYRS_IPC_ENDPOINT: "configured", Agyrs_Ipc_Token: "configured", agyrs_session_ipc: "1", agyrs_hot_reload: "1" };
  assert.deepEqual(readChildEnv(buildRegistrationEnv(server, host), [...credentials, "AGYRS_SESSION_IPC", "AGYRS_HOT_RELOAD"]),
    [null, null, "0", "0"]);
  const routing = ["AGYRS_HOST_PROFILE", "AGYRS_IPC_DIR", "AGYRS_PLUGIN_DATA", "PLUGIN_DATA"];
  assert.deepEqual(readChildEnv(buildRegistrationEnv({ AGYRS_HOST_PROFILE: "antigravity" }, host), routing),
    ["antigravity", null, null, null]);
  assert.deepEqual(readChildEnv(buildRegistrationEnv({ agyrs_ipc_dir: "target", AGYRS_PLUGIN_DATA: "private" }, host), routing),
    [null, "target", "private", null]);
});

function withMiniWorkspace(editsDepsSection, fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-hygiene-meta-"));
  try {
    fs.writeFileSync(
      path.join(dir, "Cargo.toml"),
      [
        "[workspace]",
        'resolver = "2"',
        'members = ["crates/agyrs-outline", "crates/agyrs-edits"]',
        "",
      ].join("\n"),
      "utf8"
    );
    for (const [name, extra] of [
      ["agyrs-outline", ""],
      ["agyrs-edits", editsDepsSection],
    ]) {
      const crateDir = path.join(dir, "crates", name);
      fs.mkdirSync(path.join(crateDir, "src"), { recursive: true });
      fs.writeFileSync(
        path.join(crateDir, "Cargo.toml"),
        [
          "[package]",
          `name = "${name}"`,
          'version = "0.1.0"',
          'edition = "2024"',
          "",
          extra,
          "",
        ].join("\n"),
        "utf8"
      );
      fs.writeFileSync(path.join(crateDir, "src", "lib.rs"), "pub fn ok() {}\n", "utf8");
    }
    return fn(dir);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

test("cargo metadata prod dependency guard catches plain, aliased, subtable, and target-conditional agyrs-outline deps offline", () => {
  const forbiddenCases = [
    ["plain prod dependency", '[dependencies]\nagyrs-outline = { path = "../agyrs-outline" }'],
    ["aliased package dependency", '[dependencies]\nast = { package = "agyrs-outline", path = "../agyrs-outline" }'],
    ["subtable dependency", '[dependencies.agyrs-outline]\npath = "../agyrs-outline"'],
    [
      "Windows target-conditional prod dependency",
      '[target.\'cfg(windows)\'.dependencies]\nagyrs-outline = { path = "../agyrs-outline" }',
    ],
  ];

  for (const [label, section] of forbiddenCases) {
    withMiniWorkspace(section, (wsDir) => {
      const deps = loadCargoMetadataDeps(wsDir);
      const issues = checkCrateDependencyBoundaries(
        ["crates/agyrs-outline", "crates/agyrs-edits"],
        deps
      );
      assert.ok(
        issues.some((i) => i.rule === "STAR_LAYER_VIOLATION" && i.location.includes("agyrs-edits")),
        `${label} must trigger STAR_LAYER_VIOLATION, got: ${JSON.stringify(issues)}`
      );
    });
  }

  // Dev-dependency on agyrs-outline remains allowed.
  withMiniWorkspace('[dev-dependencies]\nagyrs-outline = { path = "../agyrs-outline" }', (wsDir) => {
    const deps = loadCargoMetadataDeps(wsDir);
    const issues = checkCrateDependencyBoundaries(
      ["crates/agyrs-outline", "crates/agyrs-edits"],
      deps
    );
    assert.deepEqual(issues, [], "dev-dependency on agyrs-outline must pass");
  });
});

test("code engines can use the Win32 base but cannot depend on shell or app", () => {
  function rules(name, dep) {
    const deps = new Map([[name, { prodDeps: [dep], allWorkspaceDeps: [dep] }]]);
    return checkCrateDependencyBoundaries([`crates/${name}`], deps).map(i => i.rule);
  }
  assert.deepEqual(rules("agyrs-core", "agyrs-win32"), []);
  assert.deepEqual(rules("agyrs-win32", "agyrs-core"), ["WIN32_INTERNAL_DEP"]);
  for (const dep of ["agyrs-app", "agyrs-shell"]) {
    assert.deepEqual(rules("agyrs-mcp", dep), ["CROSS_ENGINE_REVERSE_DEP"]);
  }
});

test("PROD_UNWRAP includes inactive target branches and skips tests, comments and strings", () => {
  const raw = [
    "#[cfg(not(windows))]",
    "fn production() { value.unwrap(); }",
    'fn text() { log(".unwrap()"); } // value.unwrap()',
    "#[cfg(test)]",
    "fn fixture() { value.unwrap(); }",
  ].join("\n");
  assert.deepEqual(findProdUnwraps(extractProdEntries(raw)).map(e => e.lineNo), [2]);
});
test("PROD_ALLOW allows only win32 unsafe_code with optional reason and blocks extras", () => {
  const win32Mod = "crates/agyrs-win32/src/win32/mod.rs";
  const withReason = '#![allow(unsafe_code, reason = "Tier 1 Windows FFI quarantine module")]\n';
  assert.deepEqual(findProdAllowViolations(win32Mod, extractProdEntries(withReason)), []);

  const bare = "#![allow(unsafe_code)]\n";
  assert.deepEqual(findProdAllowViolations(win32Mod, extractProdEntries(bare)), []);

  const extraLint = '#![allow(unsafe_code, reason = "ok", dead_code)]\n';
  assert.equal(findProdAllowViolations(win32Mod, extractProdEntries(extraLint)).length, 1);

  const cfgAttrAllow = "#[cfg_attr(all(), allow(unsafe_code))]\nfn bad() {}\n";
  assert.equal(findProdAllowViolations(win32Mod, extractProdEntries(cfgAttrAllow)).length, 1);

  const otherFile = '#![allow(unsafe_code, reason = "nope")]\n';
  assert.equal(
    findProdAllowViolations("crates/agyrs-win32/src/win32/spawn.rs", extractProdEntries(otherFile)).length,
    1
  );

  const reversedReason = '#![allow(reason = "ok", unsafe_code)]\n';
  assert.equal(findProdAllowViolations(win32Mod, extractProdEntries(reversedReason)).length, 1);

  const outerAttr = '#[allow(unsafe_code, reason = "ok")]\nfn bad() {}\n';
  assert.equal(findProdAllowViolations(win32Mod, extractProdEntries(outerAttr)).length, 1);

  const spacedInnerAttr = "# ! [ allow ( dead_code ) ]\n";
  assert.equal(findProdAllowViolations(win32Mod, extractProdEntries(spacedInnerAttr)).length, 1);
});
test("PROD_EXPECT allows only the single documented fs_ops readonly exemption and blocks others", () => {
  const whitelistedSrc = [
    "fn clear() {",
    "    #[expect(",
    "        clippy::permissions_set_readonly_false,",
    '        reason = "Windows-only: clears FILE_ATTRIBUTE_READONLY before unlink"',
    "    )]",
    "    perms.set_readonly(false);",
    "}",
  ].join("\n");
  assert.deepEqual(
    findProdExpectViolations("crates/agyrs-edits/src/commit/fs_ops.rs", extractProdEntries(whitelistedSrc)),
    []
  );

  const illegalSameFile = '#[expect(clippy::unwrap_used, reason = "nope")]\nfn bad() {}\n';
  assert.equal(
    findProdExpectViolations("crates/agyrs-edits/src/commit/fs_ops.rs", extractProdEntries(illegalSameFile)).length,
    1
  );

  const illegalOtherFile = '#[expect(clippy::too_many_arguments)]\nfn bad() {}\n';
  assert.equal(
    findProdExpectViolations("crates/agyrs-edits/src/lib.rs", extractProdEntries(illegalOtherFile)).length,
    1
  );

  const spacedExpect = '# [ expect ( dead_code ) ]\nfn sneaky() {}\n';
  assert.equal(
    findProdExpectViolations("crates/agyrs-edits/src/lib.rs", extractProdEntries(spacedExpect)).length,
    1
  );

  const cfgAttrExpect = '#[cfg_attr(all(), expect(dead_code))]\nfn sneaky_cfg() {}\n';
  assert.equal(
    findProdExpectViolations("crates/agyrs-edits/src/lib.rs", extractProdEntries(cfgAttrExpect)).length,
    1
  );
});

test("WIN32_LINTS_LOCKSTEP passes on repo manifests and catches missing or drifted clippy lints", () => {
  const rootCargo = fs.readFileSync(path.join(REPO_ROOT, "Cargo.toml"), "utf8");
  const win32Cargo = fs.readFileSync(path.join(REPO_ROOT, "crates", "agyrs-win32", "Cargo.toml"), "utf8");
  assert.deepEqual(checkWin32LintsLockstep(rootCargo, win32Cargo), []);

  const missingUnwrap = win32Cargo.replace('unwrap_used = "deny"\n', "");
  const missingIssues = checkWin32LintsLockstep(rootCargo, missingUnwrap);
  assert.ok(
    missingIssues.some((i) => i.rule === "WIN32_LINTS_LOCKSTEP" && i.location.includes("unwrap_used")),
    JSON.stringify(missingIssues)
  );

  const relaxedUnsafe = win32Cargo.replace('unsafe_code = "deny"', 'unsafe_code = "warn"');
  const unsafeIssues = checkWin32LintsLockstep(rootCargo, relaxedUnsafe);
  assert.ok(
    unsafeIssues.some((i) => i.rule === "WIN32_LINTS_LOCKSTEP" && i.location.includes("unsafe_code")),
    JSON.stringify(unsafeIssues)
  );
});

test("SYNC_CLI_ONLY_DRIFT catches missing CLI-only tools in sync-plugin.ps1", () => {
  assert.deepEqual(
    checkCliOnlyToolsLockstep(
      ["diff_impact", "dep_graph", "affected_tests", "symbol_refs", "repo_map", "pack_context"],
      ["doctor", "port_listeners", "file_locks", "diff_impact", "dep_graph", "affected_tests", "symbol_refs", "repo_map", "pack_context"]
    ),
    []
  );
  const drifted = checkCliOnlyToolsLockstep(
    ["diff_impact", "dep_graph", "affected_tests"],
    ["doctor", "port_listeners", "file_locks", "diff_impact", "dep_graph"]
  );
  assert.ok(
    drifted.some((i) => i.rule === "SYNC_CLI_ONLY_DRIFT" && i.location.includes("affected_tests")),
    JSON.stringify(drifted)
  );
});

test("APP_BOOL_ENV_LOCKSTEP catches unregistered bool env switches and stale entries", () => {
  const envFlagsSrc = fs.readFileSync(
    path.join(REPO_ROOT, "crates", "agyrs-core", "src", "env_flags.rs"),
    "utf8"
  );
  const unregistered = checkAppBoolEnvLockstep(envFlagsSrc, [
    { rel: "crates/agyrs-app/src/options.rs", text: '"AGYRS_HOT_RELOAD" "AGYRS_SESSION_IPC" "AGYRS_NO_IPC" "AGYRS_ALLOW_OUTSIDE_CWD"' },
    { rel: "crates/agyrs-mcp/src/foo.rs", text: 'read_optional_env_bool("AGYRS_UNREGISTERED_BOOL")' },
  ]);
  assert.ok(
    unregistered.some((i) => i.rule === "APP_BOOL_ENV_LOCKSTEP" && i.location.includes("AGYRS_UNREGISTERED_BOOL")),
    JSON.stringify(unregistered)
  );

  const stale = checkAppBoolEnvLockstep(envFlagsSrc, [
    { rel: "crates/agyrs-app/src/options.rs", text: '"AGYRS_HOT_RELOAD" "AGYRS_SESSION_IPC" "AGYRS_NO_IPC"' },
  ]);
  assert.ok(
    stale.some((i) => i.rule === "APP_BOOL_ENV_LOCKSTEP" && i.location.includes("AGYRS_ALLOW_OUTSIDE_CWD")),
    JSON.stringify(stale)
  );
});

test("APP_BOOL_ENV_LOCKSTEP enforces registration in agyrs-snapshot except AGYRS_STABLE_PREFIX_ONLY", () => {
  const envFlagsSrc = fs.readFileSync(
    path.join(REPO_ROOT, "crates", "agyrs-core", "src", "env_flags.rs"),
    "utf8"
  );
  const appRefs = {
    rel: "crates/agyrs-app/src/options.rs",
    text: '"AGYRS_HOT_RELOAD" "AGYRS_SESSION_IPC" "AGYRS_NO_IPC" "AGYRS_ALLOW_OUTSIDE_CWD" "AGYRS_LSP_DISABLE"',
  };
  const codexRefs = {
    rel: "crates/agyrs-mcp/src/hooks/codex.rs",
    text: 'read_optional_env_bool("AGYRS_CODEX_PATCH_RECEIPT")',
  };
  const snapshotAllowed = checkAppBoolEnvLockstep(envFlagsSrc, [
    appRefs,
    codexRefs,
    {
      rel: "crates/agyrs-core/src/workspace/disk_cache.rs",
      text: '"AGYRS_INDEX_DISK_CACHE"',
    },
    {
      rel: "crates/agyrs-snapshot/src/lib.rs",
      text: 'parse_env_bool("AGYRS_STABLE_PREFIX_ONLY", v)',
    },
  ]);
  assert.deepEqual(snapshotAllowed, []);

  const snapshotUnregistered = checkAppBoolEnvLockstep(envFlagsSrc, [
    appRefs,
    codexRefs,
    {
      rel: "crates/agyrs-core/src/workspace/disk_cache.rs",
      text: '"AGYRS_INDEX_DISK_CACHE"',
    },
    {
      rel: "crates/agyrs-snapshot/src/lib.rs",
      text: 'parse_env_bool("AGYRS_STABLE_PREFIX_ONLY", v)\nenv_var_is_truthy("AGYRS_SNAPSHOT_UNREGISTERED")',
    },
  ]);
  assert.ok(
    snapshotUnregistered.some(
      (i) =>
        i.rule === "APP_BOOL_ENV_LOCKSTEP" &&
        i.location.includes("crates/agyrs-snapshot/src/lib.rs") &&
        i.location.includes("AGYRS_SNAPSHOT_UNREGISTERED")
    ),
    JSON.stringify(snapshotUnregistered)
  );
});

test("UNUSED_LIB_PUB_EXPORT catches unused lib exports and allows cross-crate, test, script, and reachable type exports", () => {
  const issues = checkWorkspaceLibPubExports(
    [
      {
        crateName: "crate-a",
        rel: "crates/crate-a/src/lib.rs",
        text: [
          "pub use inner::{",
          "  UsedStruct, ReachableNestedType, ImplReturnType, ConstType,",
          "  MultiTrait, TraitSecondRet, MultiEnum, EnumFirst, EnumSecond, DeadReexport,",
          "};",
          "pub const USED_CONST: usize = 1;",
          "pub const TYPED_VAL: ConstType = ConstType;",
          "pub const SCRIPT_TAG: usize = 9;",
          "pub const DEAD_CONST: usize = 2;",
          "pub const fn const_api() -> usize { 1 }",
          "pub const fn dead_const_fn() -> usize { 0 }",
          "pub fn used_api() -> UsedStruct { todo!() }",
          "pub fn dead_helper() {}",
          "#[cfg(test)]",
          "pub fn test_only_helper() {}",
        ].join("\n"),
      },
      {
        crateName: "crate-a",
        rel: "crates/crate-a/src/inner.rs",
        text: [
          "pub struct UsedStruct { pub nested: ReachableNestedType }",
          "impl UsedStruct {",
          "  pub fn get(&self) -> ImplReturnType { todo!() }",
          "}",
          "pub struct ReachableNestedType;",
          "pub struct ImplReturnType;",
          "pub struct ConstType;",
          "pub trait MultiTrait {",
          "  fn a(&self);",
          "  fn b(&self) -> TraitSecondRet;",
          "}",
          "pub struct TraitSecondRet;",
          "pub enum MultiEnum {",
          "  A { x: EnumFirst },",
          "  B(EnumSecond),",
          "}",
          "pub struct EnumFirst;",
          "pub struct EnumSecond;",
          "pub struct DeadReexport;",
        ].join("\n"),
      },
      {
        crateName: "crate-a",
        rel: "crates/crate-a/tests/it.rs",
        text: "use crate_a::{USED_CONST, TYPED_VAL, MultiTrait, MultiEnum, const_api};",
      },
      {
        crateName: "crate-b",
        rel: "crates/crate-b/src/main.rs",
        text: "fn main() { let _ = crate_a::used_api(); }",
      },
    ],
    ["// script checks SCRIPT_TAG"]
  );
  const locations = issues.map((i) => i.location);
  assert.equal(issues.length, 4, JSON.stringify(issues));
  assert.ok(issues.every((i) => i.rule === "UNUSED_LIB_PUB_EXPORT"));
  assert.ok(locations.some((l) => l.includes("'DeadReexport'")));
  assert.ok(locations.some((l) => l.includes("'DEAD_CONST'")));
  assert.ok(locations.some((l) => l.includes("'dead_const_fn' (pub fn)")));
  assert.ok(locations.some((l) => l.includes("'dead_helper'")));
  for (const okSym of [
    "UsedStruct",
    "ReachableNestedType",
    "ImplReturnType",
    "ConstType",
    "TraitSecondRet",
    "EnumFirst",
    "EnumSecond",
    "SCRIPT_TAG",
    "const_api",
    "test_only_helper",
  ]) {
    assert.ok(!locations.some((l) => l.includes(`'${okSym}'`)), `unexpected unused: ${okSym} -> ${JSON.stringify(issues)}`);
  }
});

test("STALE_DOC_REF catches drifted SVG counts, SECURITY.md defaults, and invalid Skill CLI/MCP params", () => {
  const staleSvgIssues = checkDocDriftPatterns(
    "docs/assets/architecture-en-dark.svg",
    "<text>3 Eager + 9 Lazy</text>"
  );
  assert.equal(staleSvgIssues.length, 1);
  assert.equal(staleSvgIssues[0].rule, "STALE_DOC_REF");
  assert.equal(checkDocDriftPatterns("README.md", "hookSpecificOutput").length, 1);
  assert.equal(checkDocDriftPatterns("scripts/prefix-budget.mjs", "Claude Code").length, 1);
  assert.deepEqual(checkDocDriftPatterns("scripts/prefix-budget.mjs", "parsed.hookSpecificOutput"), []);
  for (const label of ["5 Eager + 5 Lazy", "5 常驻 + 5 懒加载", "10 Default", "默认 10 工具"]) {
    assert.equal(checkDocDriftPatterns("docs/assets/architecture-en-dark.svg", label).length, 1);
  }

  // Historical v2.0.0 measured footnote in README remains explicitly allowed.
  assert.deepEqual(
    checkDocDriftPatterns("README.md", "| v2.0.0 | 13.2 KB (3 eager + 9 lazy) |"),
    []
  );

  const securityDrifted = [
    "- All 12 MCP tools publish annotations.",
    "- **In-memory caches only**: stays in memory.",
    "- Plugin installs enable `AGYRS_SHELL_SCRUB_ENV=1` by default.",
  ].join("\n");
  const secIssues = checkDocDriftPatterns("SECURITY.md", securityDrifted);
  assert.equal(secIssues.length, 3, JSON.stringify(secIssues));

  const skillDrifted = [
    "- `agyrs read <FILE> --start <N> --end <M>`",
    "- `log_read` (`stream: \"stdout\" | \"stderr\" | \"combined\"`)",
    "- header (`# rev:<12hex>`)",
    "- `analyze` (`action` + `target` / options)",
  ].join("\n");
  const skillIssues = checkDocDriftPatterns("skills/agyrs-code-intel/SKILL.md", skillDrifted);
  assert.equal(skillIssues.length, 4, JSON.stringify(skillIssues));
});

test("STALE_EMBEDDED_DOC catches broken help escapes, after-commit format docs, CLI-only fuzzy, and stale outline format count", () => {
  const realHelp = fs.readFileSync(
    path.join(REPO_ROOT, "crates", "agyrs-mcp", "src", "cli", "help.rs"),
    "utf8"
  );
  const realTools = fs.readFileSync(
    path.join(REPO_ROOT, "crates", "agyrs-mcp", "src", "tools.rs"),
    "utf8"
  );
  const realOutlineCargo = fs.readFileSync(
    path.join(REPO_ROOT, "crates", "agyrs-outline", "Cargo.toml"),
    "utf8"
  );
  assert.deepEqual(
    checkEmbeddedHelpAndSchemaDocs(realHelp, realTools, realOutlineCargo),
    []
  );

  const badHelp = [
    '               --fuzzy                  Rank paths (CLI only, top 5).\\n\\',
    '               -t, --type <KIND>        text | fuzzy\\n\\\\',
    '               --format                 Run project formatter on touched files after commit\\n\\',
  ].join("\n");
  const badTools = '                "format": s_bool("Format touched files after commit."),';
  const badCargo = 'description = "Tree-sitter (18 languages) and lightweight (12 formats) AST extractor"';

  const issues = checkEmbeddedHelpAndSchemaDocs(badHelp, badTools, badCargo);
  assert.equal(issues.length, 5, JSON.stringify(issues));
  assert.ok(issues.every((i) => i.rule === "STALE_EMBEDDED_DOC"));
});

test("analyze registry reads static and adapter actions only when bound to the schema", () => {
  const dispatch = 'static_actions! { Task: "task_context" => crate::run, }';
  const tools = 'pub static ANALYZE_ACTIONS: LazyLock<Vec<&str>> = LazyLock::new(|| [agyrs_analyze::STATIC_ANALYZE_ACTIONS, &["diagnostics"]].concat());\n("action", s_enum(&ANALYZE_ACTIONS, "Action"))';
  assert.deepEqual(parseAnalyzeActions(dispatch, tools), ["task_context", "diagnostics"]);
  assert.deepEqual(parseAnalyzeActions(dispatch, tools.replace("s_enum(&ANALYZE_ACTIONS", "s_enum(&OLD")), []);
  assert.deepEqual(parseAnalyzeActions("", tools), []);
});

test("ANALYZE_ACTION_LOCKSTEP requires only the navigation route in rules and checks all registry and session hints", () => {
  const actions = ["task_context", "diagnostics"];
  const realWinRule = fs.readFileSync(
    path.join(REPO_ROOT, "plugin", "rules", "AGENTS.windows.md"),
    "utf8"
  );
  const realCodeRule = fs.readFileSync(
    path.join(REPO_ROOT, "plugin", "rules", "AGENTS.windows-code.md"),
    "utf8"
  );
  const goodRules = [
    { rel: "plugin/rules/AGENTS.windows.md", text: realWinRule },
    { rel: "plugin/rules/AGENTS.windows-code.md", text: realCodeRule },
  ];
  const goodRegistry = [
    'moved_tool_hint(&normalized, true);',
    'format!("MCP `analyze` with action \'{action}\'");',
    "let moved = match normalized.as_str() {",
    ...actions.map(
      (a) =>
        `  "${a}" => Some(MovedHint::Analyze { cli: "${a.replace(/_/g, "-")}", action: "${a}" }),`
    ),
    '  "lsp" | "lsp_status" => Some(MovedHint::CliOnly { cli: "lsp" }),',
    "  _ => None,",
    "};",
  ].join("\n");
  const goodSessionHelpers = [
    "pub(crate) fn format_unknown_tool_error(name: &str) -> String {",
    "  crate::registry::moved_tool_hint(&normalized, false).unwrap_or_default()",
    "}",
  ].join("\n");

  assert.deepEqual(
    checkAnalyzeActionLockstep(actions, goodRules, goodRegistry, goodSessionHelpers),
    []
  );
  const sharedRegistry = fs.readFileSync(
    path.join(REPO_ROOT, "crates", "agyrs-app", "src", "registry.rs"), "utf8"
  );
  assert.deepEqual(checkAnalyzeActionLockstep(actions, goodRules, sharedRegistry, goodSessionHelpers), []);
  const disconnected = sharedRegistry.replaceAll("ANALYZE_ACTIONS", "OTHER_ACTIONS");
  assert.ok(checkAnalyzeActionLockstep(actions, goodRules, disconnected, goodSessionHelpers)
    .some((issue) => issue.location.includes("task_context")));

  assert.deepEqual(checkAnalyzeActionLockstep(
    actions, [{ text: "Use `analyze` action `task_context`." }], goodRegistry, goodSessionHelpers
  ), []);
  const missingActionIssues = checkAnalyzeActionLockstep(
    actions,
    [
      { rel: "plugin/rules/AGENTS.windows.md", text: realWinRule.replace("`task_context`", "`diagnostics`") },
      goodRules[1],
    ],
    goodRegistry,
    goodSessionHelpers
  );
  assert.ok(
    missingActionIssues.some(
      (i) =>
        i.rule === "ANALYZE_ACTION_LOCKSTEP" &&
        i.location.includes("AGENTS.windows.md") &&
        i.location.includes("task_context")
    ),
    JSON.stringify(missingActionIssues)
  );

  // Rule containing outdated CLI-only phrasing in place of MCP `analyze`.
  const legacyCliIssues = checkAnalyzeActionLockstep(
    actions,
    [
      goodRules[0],
      {
        rel: "plugin/rules/AGENTS.windows-code.md",
        text: `${realCodeRule}\nRun \`agyrs diagnostics|semantic-refs|lsp\`.`,
      },
    ],
    goodRegistry,
    goodSessionHelpers
  );
  assert.ok(
    legacyCliIssues.some(
      (i) =>
        i.rule === "ANALYZE_ACTION_LOCKSTEP" &&
        i.location.includes("AGENTS.windows-code.md")
    ),
    JSON.stringify(legacyCliIssues)
  );

  // registry.rs misusing MovedHint::CliOnly for an analyze action.
  const cliOnlyRegistry = goodRegistry.replace(
    '"diagnostics" => Some(MovedHint::Analyze { cli: "diagnostics", action: "diagnostics" }),',
    '"diagnostics" => Some(MovedHint::CliOnly { cli: "diagnostics" }),'
  );
  const cliOnlyIssues = checkAnalyzeActionLockstep(
    actions,
    goodRules,
    cliOnlyRegistry,
    goodSessionHelpers
  );
  assert.ok(
    cliOnlyIssues.some(
      (i) =>
        i.rule === "ANALYZE_ACTION_LOCKSTEP" &&
        i.location.includes("registry.rs") &&
        i.location.includes("diagnostics") &&
        i.location.includes("CliOnly")
    ),
    JSON.stringify(cliOnlyIssues)
  );

  const missingSessionHint = goodSessionHelpers.replace("moved_tool_hint", "other_hint");
  const sessionIssues = checkAnalyzeActionLockstep(
    actions,
    goodRules,
    goodRegistry,
    missingSessionHint
  );
  assert.ok(
    sessionIssues.some(
      (i) =>
        i.rule === "ANALYZE_ACTION_LOCKSTEP" &&
        i.location.includes("session_helpers.rs") &&
        i.location.includes("format_unknown_tool_error")
    ),
    JSON.stringify(sessionIssues)
  );
});

test("extractProdEntries skips multi-line/spaced cfg(all(..., test, ...)) and array-signature test fns while keeping not(test) and any(test, ...)", () => {
  const src = [
    "pub fn prod_before() {}",
    "#[cfg(all(test, windows))]",
    "mod win_tests {",
    "    fn t() { Some(1).unwrap(); }",
    "}",
    "# [ cfg (",
    "    all(windows, test)",
    ") ]",
    "fn array_helper() -> [u8; 4] {",
    "    Some([0u8; 4]).unwrap()",
    "}",
    "#[cfg(all(not(test), windows))]",
    "pub fn prod_only() { Some(2).unwrap(); }",
    "#[cfg(any(test, doctest))]",
    "pub fn doctest_shared() { Some(3).unwrap(); }",
  ].join("\n");
  const prod = extractProdEntries(src);
  const unwraps = findProdUnwraps(prod).map((e) => e.lineNo);
  assert.deepEqual(unwraps, [13, 15]);
});

test("extractCrateTargets tracks module depth and inline mods for super:: and super::super::", () => {
  const topSrc = [
    "use super::{alpha::Item, beta, self};",
    "fn f() { super::gamma::run(); crate::delta::go(); }",
    "mod inner {",
    "    use super::local_sibling;",
    "    use super::super::escaped_from_inner;",
    "}",
  ].join("\n");
  assert.deepEqual([...extractCrateTargets(topSrc)].sort(), ["delta"]);
  assert.deepEqual([...extractCrateTargets(topSrc, { moduleDepth: 1 })].sort(), [
    "alpha",
    "beta",
    "delta",
    "escaped_from_inner",
    "gamma",
  ]);

  const nestedSrc = [
    "use super::same_top_mod;",
    "use super::super::{cross_a::X, cross_b};",
    "use super::{super::cross_c, inner_helper};",
    "fn g() { super::super::cross_d::run(); }",
  ].join("\n");
  assert.deepEqual([...extractCrateTargets(nestedSrc, { moduleDepth: 2 })].sort(), [
    "cross_a",
    "cross_b",
    "cross_c",
    "cross_d",
  ]);
});

test("anti-regrowth guards block plans/archives/specs/changes, unregistered root docs, specs not linked in AGENTS.md, and retired agyrs-shell CLI docs", (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-anti-regrowth-"));
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }));
  fs.mkdirSync(path.join(tmp, "plans"), { recursive: true });
  fs.mkdirSync(path.join(tmp, "specs", "changes"), { recursive: true });
  fs.mkdirSync(path.join(tmp, "docs"), { recursive: true });
  fs.writeFileSync(path.join(tmp, "AGENTS.md"), "# AGENTS\n");
  fs.writeFileSync(path.join(tmp, "PLAN.md"), "# Stray plan\n");
  fs.writeFileSync(path.join(tmp, "HANDOFF.md"), "# Legacy handoff\n");
  fs.writeFileSync(path.join(tmp, "specs", "NON_GOALS.md"), "# Non-Goals\n");
  fs.writeFileSync(path.join(tmp, "specs", "readme_only.md"), "# Mentioned only in README\n");
  fs.writeFileSync(path.join(tmp, "docs", "guide.md"), "# Guide\n");

  const rootIssues = checkRootMarkdownAllowlist(tmp);
  assert.equal(rootIssues.length, 2, JSON.stringify(rootIssues));
  assert.ok(rootIssues.every((i) => i.rule === "SHADOW_DOC"));
  assert.ok(rootIssues.some((i) => i.location.includes("PLAN.md")));
  assert.ok(rootIssues.some((i) => i.location.includes("HANDOFF.md")));

  const dirIssues = checkForbiddenPlanArchiveDirs(tmp);
  assert.equal(dirIssues.length, 2, JSON.stringify(dirIssues));
  assert.ok(dirIssues.some((i) => i.rule === "FORBIDDEN_PLAN_ARCHIVE_DIR" && i.location.includes("plans/")));
  assert.ok(dirIssues.some((i) => i.rule === "FORBIDDEN_PLAN_ARCHIVE_DIR" && i.location.includes("specs/changes/")));

  const agentsText = "See [Non-Goals](specs/NON_GOALS.md).";
  const indexCorpus = `${agentsText}\nSee [Extra](specs/readme_only.md) and [Guide](docs/guide.md).`;
  const docIssues = checkOrphanDocsAndSpecs(tmp, indexCorpus, agentsText);
  assert.equal(docIssues.length, 1, JSON.stringify(docIssues));
  assert.equal(docIssues[0].rule, "ORPHAN_DOC");
  assert.ok(docIssues[0].location.includes("specs/readme_only.md"));
  fs.mkdirSync(path.join(tmp, "scripts"), { recursive: true });
  fs.writeFileSync(path.join(tmp, "scripts", "experiment.md"), "# Experiment\n");
  assert.ok(checkOrphanDocsAndSpecs(tmp, indexCorpus, agentsText).some(
    issue => issue.rule === "ORPHAN_DOC" && issue.location.includes("scripts/experiment.md")
  ));
  assert.ok(
    getManagedDocFiles(tmp).some(file => file.endsWith(path.join("scripts", "experiment.md"))),
    "scripts/*.md must be included in managed doc link and drift checks"
  );

  const retiredShellIssues = checkRetiredShellCliDocs([
    { rel: "crates/agyrs-shell/Cargo.toml", text: 'description = "Windows shell and diagnostics MCP server and CLI"' },
    { rel: "crates/agyrs-shell/tests/architecture.rs", text: "//! 1. DAG across `src/*` (including `src/main.rs`)." },
    { rel: "crates/agyrs-shell/src/cli/mod.rs", text: "/// Print version (`agyrs-shell <version>`)\n/// `%LOCALAPPDATA%\\agyrs-shell`" },
    { rel: "crates/agyrs-shell/src/cli/exec_cmd.rs", text: "//! One-shot (`agyrs-shell exec`)." },
  ]);
  assert.equal(retiredShellIssues.length, 4, JSON.stringify(retiredShellIssues));
  assert.ok(retiredShellIssues.every((i) => i.rule === "STALE_EMBEDDED_DOC"));
});

test("IPC_FORWARDABLE_LOCKSTEP and WRITE_TOOL_SSOT_LOCKSTEP catch missing tools, hardcoded triples, and raw CLI dir-policy bypasses", () => {
  const ssot = {
    codeTools: ["batch_search", "apply_edits", "checkpoint", "rename_symbol", "code_actions"],
    ipcOnlyCodeTools: ["diff_impact", "lsp_status"],
    codeWriteTools: ["apply_edits", "checkpoint", "rename_symbol", "code_actions"],
  };
  const goodIpcMod = `pub const IPC_FORWARDABLE_TOOLS: &[&str] = &[\n  "batch_search", "apply_edits", "checkpoint", "rename_symbol", "code_actions", "diff_impact", "lsp_status",\n];`;
  const goodProto = `pub(crate) const FILE_WRITE_TOOLS: &[&str] = &["apply_edits", "rename_symbol", "code_actions"];\npub fn is_file_write_tool(name: &str) -> bool { FILE_WRITE_TOOLS.contains(&name) }\nfn run(name: &str) { if is_file_write_tool(name) {} }`;
  const goodTools = `fn rejected_before_dispatch(name: &str) { if crate::protocol::is_file_write_tool(name) {} }`;
  const goodConn = `let can_apply = match requested_tool { Some(t) if crate::protocol::is_file_write_tool(t) => true, _ => false };`;
  const goodClient = `if crate::protocol::is_file_write_tool(req.tool_name) {}`;
  const goodSupervisor = `let ok = agyrs_mcp::protocol::is_file_write_tool(bare) || bare == "checkpoint";`;
  const goodCli = [
    { tool: "apply_edits", rel: "cli/apply.rs", text: "let b = super::options::has_env_write_dir_policy();" },
    { tool: "rename_symbol", rel: "cli/rename_symbol.rs", text: "let b = super::options::has_env_write_dir_policy();" },
    { tool: "code_actions", rel: "cli/semantic.rs", text: "let b = !inspect && super::options::has_env_write_dir_policy();" },
  ];
  assert.deepEqual(
    checkIpcAndWriteToolsLockstep(ssot, goodIpcMod, goodConn, goodClient, goodProto, goodTools, goodCli, goodSupervisor),
    []
  );

  // Missing tool in IPC_FORWARDABLE_TOOLS
  const missingIpc = checkIpcAndWriteToolsLockstep(
    ssot,
    goodIpcMod.replace('"lsp_status",', ""),
    goodConn,
    goodClient,
    goodProto,
    goodTools,
    goodCli,
    goodSupervisor
  );
  assert.ok(
    missingIpc.some((i) => i.rule === "IPC_FORWARDABLE_LOCKSTEP" && i.location.includes("lsp_status")),
    JSON.stringify(missingIpc)
  );

  // Reordered hardcoded write-tool slice or supervisor cancellation drift
  const reorderedSliceClient = checkIpcAndWriteToolsLockstep(
    ssot,
    goodIpcMod,
    goodConn,
    `let ok = &["code_actions", "apply_edits", "rename_symbol"].contains(&req.tool_name);`,
    goodProto,
    goodTools,
    goodCli,
    `let ok = matches!(bare, "apply_edits" | "checkpoint" | "rename_symbol");`
  );
  assert.ok(
    reorderedSliceClient.some((i) => i.rule === "WRITE_TOOL_SSOT_LOCKSTEP" && i.location.includes("client.rs")),
    JSON.stringify(reorderedSliceClient)
  );
  assert.ok(
    reorderedSliceClient.some((i) => i.rule === "WRITE_TOOL_SSOT_LOCKSTEP" && i.location.includes("supervisor/protocol.rs")),
    JSON.stringify(reorderedSliceClient)
  );

  // Hand-rolled ENV_READ_ONLY_DIRS bypass in a write CLI handler
  const rawBypassCli = checkIpcAndWriteToolsLockstep(
    ssot,
    goodIpcMod,
    goodConn,
    goodClient,
    goodProto,
    goodTools,
    [
      goodCli[0],
      { tool: "rename_symbol", rel: "cli/rename_symbol.rs", text: "let b = std::env::var_os(ENV_READ_ONLY_DIRS).is_some();" },
      goodCli[2],
    ],
    goodSupervisor
  );
  assert.ok(
    rawBypassCli.some((i) => i.rule === "WRITE_CLI_POLICY_BYPASS" && i.location.includes("rename_symbol.rs")),
    JSON.stringify(rawBypassCli)
  );

  // Adding a 4th direct write tool without updating FILE_WRITE_TOOLS or registering its CLI bypass check
  const missingNewWriteCli = checkIpcAndWriteToolsLockstep(
    { ...ssot, codeWriteTools: [...ssot.codeWriteTools, "format_file"] },
    goodIpcMod,
    goodConn,
    goodClient,
    goodProto,
    goodTools,
    goodCli,
    goodSupervisor
  );
  assert.ok(
    missingNewWriteCli.some((i) => i.rule === "WRITE_TOOL_SSOT_LOCKSTEP" && i.location.includes("format_file")),
    JSON.stringify(missingNewWriteCli)
  );
  assert.ok(
    missingNewWriteCli.some((i) => i.rule === "WRITE_CLI_POLICY_BYPASS" && i.location.includes("format_file")),
    JSON.stringify(missingNewWriteCli)
  );
});

test("CODEX_MANIFEST_LOCKSTEP, HOST_EAGER_LOCKSTEP, and HOST_SKILLS_LOCKSTEP catch Codex & Antigravity manifest, env, eager, hook, and skill drift", () => {
  const realBundle = {
    pluginJson: fs.readFileSync(path.join(REPO_ROOT, "codex", "plugin.json"), "utf8"),
    marketplaceJson: fs.readFileSync(path.join(REPO_ROOT, "codex", "marketplace.json"), "utf8"),
    mcpJson: fs.readFileSync(path.join(REPO_ROOT, "codex", "mcp.json"), "utf8"),
    hooksJson: fs.readFileSync(path.join(REPO_ROOT, "codex", "hooks.json"), "utf8"),
  };
  const realAgyBundle = {
    syncPluginSrc: fs.readFileSync(path.join(REPO_ROOT, "scripts", "sync-plugin.ps1"), "utf8"),
    verifyInstallSrc: fs.readFileSync(path.join(REPO_ROOT, "scripts", "verify-install.mjs"), "utf8"),
    hooksTemplateJson: fs.readFileSync(path.join(REPO_ROOT, "plugin", "hooks.template.json"), "utf8"),
  };
  const realBudget = fs.readFileSync(path.join(REPO_ROOT, "scripts", "prefix-budget.mjs"), "utf8");
  const realSyncCodex = fs.readFileSync(path.join(REPO_ROOT, "scripts", "sync-codex.ps1"), "utf8");
  const ssot = {
    codeEager: ["batch_search", "apply_edits", "quick_outline", "read_slices"],
    codexEager: ["batch_search", "read_slices", "exec"],
  };
  const skills = ["agyrs-code-intel", "agyrs-edit-shell"];

  assert.deepEqual(
    checkCodexAndHostProfilesLockstep(ssot, realBundle, realBudget, realSyncCodex, skills, realAgyBundle),
    []
  );

  // Reject a wrapper, lost overrides, missing timeouts and misrouted hook events independently.
  const badMcp = JSON.parse(realBundle.mcpJson);
  const server = badMcp.mcpServers.agyrs;
  server.env.AGYRS_SHELL_SCRUB_ENV = "0";
  server.command = "cmd.exe";
  server.args = ["/c", "bin\\start-mcp.cmd"];
  server.env_vars = server.env_vars.filter(key => key !== "AGYRS_IPC_DIR");
  delete server.startup_timeout_sec;
  server.tool_timeout_sec = 30;
  const badHooks = JSON.parse(realBundle.hooksJson);
  badHooks.hooks.PostToolUse[0].hooks[0].command = badHooks.hooks.PreToolUse[0].hooks[0].command;
  badHooks.hooks.PreToolUse[0].hooks[0].command = "powershell.exe -Command start-mcp.cmd hook-codex PreToolUse";
  const manifestIssues = checkCodexAndHostProfilesLockstep(
    ssot,
    { ...realBundle, mcpJson: JSON.stringify(badMcp), hooksJson: JSON.stringify(badHooks) },
    realBudget,
    realSyncCodex,
    skills,
    realAgyBundle
  );
  for (const field of ["AGYRS_SHELL_SCRUB_ENV", "mcp.json command", "mcp.json args", "AGYRS_IPC_DIR",
    "startup_timeout_sec", "tool_timeout_sec", "hooks.json PreToolUse", "hooks.json PostToolUse"]) {
    assert.ok(manifestIssues.some(i => i.rule === "CODEX_MANIFEST_LOCKSTEP" && i.location.includes(field)),
      JSON.stringify(manifestIssues));
  }

  // Drifted Codex eager list in prefix-budget.mjs
  const badBudget = realBudget.replace(
    'eager: ["batch_search", "exec", "read_slices"]',
    'eager: ["batch_search", "exec"]'
  );
  const eagerIssues = checkCodexAndHostProfilesLockstep(
    ssot,
    realBundle,
    badBudget,
    realSyncCodex,
    skills,
    realAgyBundle
  );
  assert.ok(
    eagerIssues.some((i) => i.rule === "HOST_EAGER_LOCKSTEP" && i.location.includes("read_slices")),
    JSON.stringify(eagerIssues)
  );

  // Extra skill directory not wired into sync-codex.ps1, sync-plugin.ps1, verify-install.mjs, or prefix-budget.mjs
  const skillIssues = checkCodexAndHostProfilesLockstep(
    ssot,
    realBundle,
    realBudget,
    realSyncCodex,
    [...skills, "agyrs-extra"],
    realAgyBundle
  );
  assert.equal(
    skillIssues.filter((i) => i.rule === "HOST_SKILLS_LOCKSTEP").length,
    4,
    JSON.stringify(skillIssues)
  );

  // Drifted Antigravity hooks template matcher
  const badAgyHooks = realAgyBundle.hooksTemplateJson.replace('"edit_file|write_file"', '"edit_file"');
  const agyHookIssues = checkCodexAndHostProfilesLockstep(
    ssot,
    realBundle,
    realBudget,
    realSyncCodex,
    skills,
    { ...realAgyBundle, hooksTemplateJson: badAgyHooks }
  );
  assert.ok(
    agyHookIssues.some((i) => i.rule === "ANTIGRAVITY_HOOKS_LOCKSTEP" && i.location.includes("PreToolUse")),
    JSON.stringify(agyHookIssues)
  );
});

test("NO_ABS_PATH_IN_TEST_PATH_CHECK blocks multiline abs paths and braceless walk closures without false-positiving on rel_posix_under", () => {
  const goodSrc = [
    "fn check(rel: &str, canon_root: &Path, p: &Path) -> bool {",
    "    let _ = walk_repo_files(canon_root, root, 1, dl, |p, rel| !is_test_path(Path::new(rel)));",
    "    let _ = is_test_path(Path::new(rel_posix_under(canon_root, p).as_deref().unwrap_or(\"\")));",
    "    is_test_path(Path::new(rel))",
    "}",
  ].join("\n");
  assert.deepEqual(
    findAbsPathTestPathViolations("crates/demo/src/lib.rs", extractProdEntries(goodSrc)),
    []
  );

  const badSrc = [
    "fn bad(abs_path: &Path, root: &Path) {",
    "    let _ = is_test_path(",
    "        abs_path,",
    "    );",
    "    let _ = is_test_path(path.strip_prefix(root).unwrap_or(path));",
    "    let _ = walk_repo_files(canon, root, 1, dl, |p, _| !is_test_path(p));",
    "    let _ = walk_repo_files(canon, root, 1, dl, |q, _| {",
    "        is_dep_graph_source_path(q) && !is_test_path(q)",
    "    });",
    "}",
  ].join("\n");
  const issues = findAbsPathTestPathViolations("crates/demo/src/bad.rs", extractProdEntries(badSrc));
  assert.equal(issues.length, 4, JSON.stringify(issues));
  assert.ok(issues.every((i) => i.rule === "NO_ABS_PATH_IN_TEST_PATH_CHECK"));
});
