import assert from "node:assert/strict";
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

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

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
