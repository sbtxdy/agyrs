import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  checkCrateDependencyBoundaries,
  checkWin32LintsLockstep,
  extractProdEntries,
  findProdExpectViolations,
  loadCargoMetadataDeps,
} from "../scripts/check-hygiene.mjs";
import { buildRegistrationEnv } from "../scripts/child-env.mjs";
import { buildIsolatedEnv } from "./sandbox-env.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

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

  // Simulate a successful native command which writes no reporter output.
  check(["-Command", "function node { $global:LASTEXITCODE = 0 }; & ./scripts/check.ps1 hygiene -Compact; exit $LASTEXITCODE"],
    4, /missing the Node TAP pass count/);

  // Non-Node step [SKIP] lines must surface in SKIPPED notes rather than passing silently.
  fs.writeFileSync(
    path.join(dir, "scripts", "check-hygiene.mjs"),
    'console.log("[SKIP] env_dependent_test: missing host tool\\nfixture hygiene");'
  );
  check(["-File", runner, "hygiene", "-Compact"], 0, /SKIPPED: .*Repository hygiene & boundary guard: 1 env-skipped \(\[SKIP\]\)/);
});

test("Windows child processes see isolated IPC and state settings regardless of inherited casing", {
  skip: process.platform !== "win32",
}, t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-child-env-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const host = {
    SystemRoot: process.env.SystemRoot, Agyrs_Ipc_Endpoint: "host", agyrs_ipc_token: "host",
    LocalAppData: "host", xdg_state_home: "host", Agyrs_Ipc_Dir: "host",
  };
  function readChildEnv(env, keys) {
    const script = "console.log(JSON.stringify(process.argv.slice(1).map(k => process.env[k])))";
    return JSON.parse(execFileSync(process.execPath, ["-e", script, ...keys], { env, encoding: "utf8" }));
  }
  const credentials = ["AGYRS_IPC_ENDPOINT", "AGYRS_IPC_TOKEN"];
  assert.deepEqual(readChildEnv(buildIsolatedEnv(dir, {}, host),
    [...credentials, "LOCALAPPDATA", "XDG_STATE_HOME", "AGYRS_IPC_DIR"]),
    [null, null, dir, dir, path.join(dir, "ipc")]);
  const explicit = { agyrs_ipc_endpoint: "test-endpoint", AGYRS_IPC_TOKEN: "test-token", localappdata: null };
  assert.deepEqual(readChildEnv(buildIsolatedEnv(dir, explicit, host), [...credentials, "LOCALAPPDATA"]),
    ["test-endpoint", "test-token", null]);

  const server = { AGYRS_IPC_ENDPOINT: "configured", Agyrs_Ipc_Token: "configured", agyrs_session_ipc: "1", agyrs_hot_reload: "1" };
  assert.deepEqual(readChildEnv(buildRegistrationEnv(server, host), [...credentials, "AGYRS_SESSION_IPC", "AGYRS_HOT_RELOAD"]),
    [null, null, "0", "0"]);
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
