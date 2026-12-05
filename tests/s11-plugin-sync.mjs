import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { performance } from "node:perf_hooks";

function findWindowsShell() {
  for (const exe of ["pwsh", "powershell"]) {
    try {
      execFileSync(exe, ["-NoProfile", "-Command", "$PSVersionTable.PSVersion.ToString()"], {
        stdio: "ignore",
        timeout: 15_000,
      });
      return exe;
    } catch {
      // Try next PowerShell host.
    }
  }
  throw new Error("Neither `pwsh` nor `powershell` was found in PATH on Windows");
}

function runSyncScript({
  repoRoot,
  cwd = repoRoot,
  pluginDir,
  binPath = "",
  shellTools = "",
  shellEagerTools = "",
  shellBashPath = "",
  scrubEnv = undefined,
  preserveEnv = "",
  skipShell = false,
  skipChecks = true,
  skipRules = false,
  dryRun = false,
  forceTemplates = false,
  forceRules = false,
}) {
  if (process.platform === "win32") {
    const shell = findWindowsShell();
    const script = path.join(repoRoot, "scripts", "sync-plugin.ps1");
    const args = [
      "-NoProfile",
      ...(shell === "powershell" ? ["-ExecutionPolicy", "Bypass"] : []),
      "-File",
      script,
      "-PluginDir",
      pluginDir,
    ];
    if (binPath) {
      args.push("-BinaryPath", binPath);
    }
    if (shellTools) {
      args.push("-ShellTools", shellTools);
    }
    if (shellEagerTools) {
      args.push("-ShellEagerTools", shellEagerTools);
    }
    if (shellBashPath) {
      args.push("-ShellBashPath", shellBashPath);
    }
    if (scrubEnv === true) {
      args.push("-ScrubEnv");
    } else if (scrubEnv === false) {
      args.push("-ScrubEnv:$false");
    }
    if (preserveEnv) {
      args.push("-PreserveEnv", preserveEnv);
    }
    if (skipShell) args.push("-SkipShell");
    if (skipChecks) args.push("-SkipChecks");
    if (skipRules) args.push("-SkipRules");
    if (dryRun) args.push("-DryRun");
    if (forceTemplates) args.push("-ForceTemplates");
    if (forceRules) args.push("-ForceRules");
    const stdout = execFileSync(shell, args, {
      cwd,
      encoding: "utf8",
      timeout: 60_000,
      stdio: ["ignore", "pipe", "pipe"],
    });
    return stdout;
  }

  const script = path.join(repoRoot, "scripts", "install-plugin.sh");
  const args = [script, "--plugin-dir", pluginDir];
  if (binPath) {
    args.push("--binary", binPath);
  }
  if (skipChecks) args.push("--skip-checks");
  if (skipRules) args.push("--skip-rules");
  if (dryRun) args.push("--dry-run");
  if (forceTemplates) args.push("--force-templates");
  if (forceRules) args.push("--force-rules");
  const stdout = execFileSync("bash", args, {
    cwd,
    encoding: "utf8",
    timeout: 60_000,
    stdio: ["ignore", "pipe", "pipe"],
  });
  return stdout;
}

function sha256File(filePath) {
  return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function assertNoUtf8Bom(filePath) {
  const buf = fs.readFileSync(filePath);
  assert.ok(
    !(buf.length >= 3 && buf[0] === 0xef && buf[1] === 0xbb && buf[2] === 0xbf),
    `Expected UTF-8 without BOM: ${filePath}`,
  );
  return buf;
}

function readJsonNoBom(filePath) {
  const buf = assertNoUtf8Bom(filePath);
  const raw = buf.toString("utf8");
  return { raw, parsed: JSON.parse(raw) };
}

function spawnExclusiveFileLockWindows(filePath) {
  const shell = findWindowsShell();
  const cmd = [
    "$fs = [System.IO.File]::Open($env:AGYRS_LOCK_PATH, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)",
    "try { [Console]::Out.WriteLine('LOCKED'); [Console]::Out.Flush(); [void][Console]::In.ReadLine() } finally { $fs.Dispose() }",
  ].join("; ");
  return new Promise((resolve, reject) => {
    const child = spawn(shell, ["-NoProfile", "-Command", cmd], {
      env: { ...process.env, AGYRS_LOCK_PATH: filePath },
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
    });
    let stdout = "";
    let stderr = "";
    let settled = false;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        try {
          child.kill();
        } catch {}
        reject(new Error(`Timed out waiting for exclusive lock on ${filePath}. stderr=${stderr}`));
      }
    }, 15_000);

    child.on("error", (err) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(err);
      }
    });

    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });

    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
      if (!settled && stdout.includes("LOCKED")) {
        settled = true;
        clearTimeout(timer);
        resolve(child);
      }
    });

    child.once("exit", (code) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(new Error(`Exclusive lock helper exited early (${code}). stderr=${stderr}`));
      }
    });
  });
}

function spawnLockedMcpProcess(exePath, args = []) {
  return new Promise((resolve, reject) => {
    const child = spawn(exePath, args, {
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
    });
    let buf = "";
    let settled = false;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        try {
          child.kill();
        } catch {}
        reject(new Error(`Timed out waiting for initialize from ${exePath}`));
      }
    }, 15_000);

    child.on("error", (err) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(err);
      }
    });

    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      buf += chunk;
      const nl = buf.indexOf("\n");
      if (nl !== -1 && !settled) {
        const line = buf.slice(0, nl).trim();
        if (line) {
          const msg = JSON.parse(line);
          if (msg.id === 1 && msg.result) {
            settled = true;
            clearTimeout(timer);
            resolve(child);
          }
        }
      }
    });

    const req = JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: {
        protocolVersion: "2024-11-05",
        capabilities: {},
        clientInfo: { name: "s11-lock-holder", version: "1.0" },
      },
    });
    child.stdin.write(`${req}\n`);
  });
}

function stopChild(child) {
  if (!child) return Promise.resolve();
  return new Promise((resolve) => {
    if (child.exitCode !== null || child.killed) {
      resolve();
      return;
    }
    const timer = setTimeout(() => {
      try {
        child.kill("SIGKILL");
      } catch {}
    }, 3_000);
    child.once("exit", () => {
      clearTimeout(timer);
      resolve();
    });
    try {
      child.stdin.end();
    } catch {}
    try {
      child.kill();
    } catch {}
  });
}

/**
 * S11: End-to-end verification of `scripts/sync-plugin.ps1` (Windows) and
 * `scripts/install-plugin.sh` (macOS/Linux) in an isolated temp directory with
 * spaces in its path — never touching the user's real plugin installation.
 */
export async function s11PluginPackagingAndSync({
  repoRoot,
  binPath,
  makeTmpDir,
}) {
  const t0 = performance.now();
  const baseTmp = fs.realpathSync.native(makeTmpDir("s11-plugin"));
  // Intentionally include spaces in the target path to verify quoting & JSON escaping.
  const pluginDir = path.join(baseTmp, "agyrs plugin dir");
  const binName = process.platform === "win32" ? "agyrs.exe" : "agyrs";
  const targetBin = path.join(pluginDir, "bin", binName);
  const serviceName = process.platform === "win32" ? "agyrs" : "code";
  const mcpConfigPath = path.join(pluginDir, "mcp_config.json");
  const hooksConfigPath = path.join(pluginDir, "hooks.json");

  const targetRulesPath = path.join(pluginDir, "rules", "AGENTS.md");
  const rulesManifestPath = path.join(pluginDir, ".rules-sha256");
  const codeOnlyRuleFile =
    process.platform === "win32" ? "AGENTS.windows-code.md" : "AGENTS.unix.md";
  const codeOnlyRuleRaw = fs.readFileSync(
    path.join(repoRoot, "plugin", "rules", codeOnlyRuleFile),
    "utf8",
  );

  let lockHolder = null;
  let sourceLockHolder = null;
  try {
    // 1. Dry-run (code-only on Windows via -SkipShell; standard on Unix) must not mutate disk.
    const dryOut = runSyncScript({
      repoRoot,
      pluginDir,
      binPath,
      skipShell: true,
      dryRun: true,
    });
    assert.ok(dryOut.includes("[DryRun]"), `Expected [DryRun] output, got:\n${dryOut}`);
    assert.ok(
      dryOut.includes(".rules-sha256"),
      `Expected [DryRun] rules preservation hint, got:\n${dryOut}`,
    );
    assert.ok(
      dryOut.includes(".install-manifest.json"),
      `Expected [DryRun] install manifest hint, got:\n${dryOut}`,
    );
    assert.equal(fs.existsSync(pluginDir), false, "DryRun must not create target pluginDir");

    // 2. First code-only install into spaced path: renders valid UTF-8 (no BOM) JSON & syncs assets/rules/skills.
    runSyncScript({ repoRoot, pluginDir, binPath, skipShell: true });

    const verifyScript = path.join(repoRoot, "scripts", "verify-install.mjs");
    const installManifestPath = path.join(pluginDir, ".install-manifest.json");
    assert.ok(fs.existsSync(installManifestPath), "Missing .install-manifest.json");
    const { parsed: codeInstallManifest } = readJsonNoBom(installManifestPath);
    assert.equal(codeInstallManifest.schema_version, 1);
    assert.equal(codeInstallManifest.plugin_name, "agyrs");
    assert.equal(codeInstallManifest.mode, "code-only");
    assert.equal(codeInstallManifest.rules_customized, false);
    assert.match(codeInstallManifest.bundle_sha256 || "", /^[0-9a-f]{64}$/);
    assert.equal(codeInstallManifest.binaries?.agyrs?.sha256, sha256File(targetBin));
    assert.equal(codeInstallManifest.binaries?.agyrs?.build_info?.name, "agyrs");

    const codeVerifyRaw = execFileSync(
      process.execPath,
      [verifyScript, "--plugin-dir", pluginDir, "--mode", "code-only", "--check-source", "--json"],
      { cwd: repoRoot, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    );
    const codeVerify = JSON.parse(codeVerifyRaw);
    assert.equal(codeVerify.ok, true, `Code-only install verify failed: ${codeVerifyRaw}`);
    assert.equal(codeVerify.errors.length, 0);

    assert.ok(fs.existsSync(targetBin), `Missing installed binary: ${targetBin}`);
    assert.ok(fs.existsSync(path.join(pluginDir, "plugin.json")), "Missing plugin.json");
    assert.ok(fs.existsSync(path.join(pluginDir, "LICENSE")), "Missing LICENSE");
    assert.ok(fs.existsSync(path.join(pluginDir, "assets", "logo.svg")), "Missing assets/logo.svg");
    assert.ok(fs.existsSync(targetRulesPath), "Missing rules/AGENTS.md");
    assert.equal(
      fs.readFileSync(targetRulesPath, "utf8"),
      codeOnlyRuleRaw,
      `Code-only install should install plugin/rules/${codeOnlyRuleFile}`,
    );
    assert.ok(fs.existsSync(rulesManifestPath), "Missing .rules-sha256 manifest in plugin root");
    assert.equal(
      fs.existsSync(path.join(pluginDir, "rules", ".rules-sha256")),
      false,
      ".rules-sha256 must NOT live inside rules/ where the host would load it as a rule",
    );
    assertNoUtf8Bom(rulesManifestPath);
    assert.ok(
      fs.existsSync(path.join(pluginDir, "skills", "agyrs-cli", "SKILL.md")),
      "Missing synced agyrs-cli skill",
    );
    assert.equal(
      fs.existsSync(path.join(pluginDir, "skills", "agyrs-shell")),
      false,
      "Code-only / Unix install must omit Windows-only agyrs-shell skill",
    );

    const { raw: mcpRaw, parsed: mcpJson } = readJsonNoBom(mcpConfigPath);
    assert.ok(!mcpRaw.includes("__AGYRS_BIN__"), "Unrendered __AGYRS_BIN__ placeholder");
    assert.equal(mcpJson.mcpServers[serviceName].command, targetBin);
    assert.equal(mcpJson.mcpServers.shell, undefined);
    if (process.platform === "win32") {
      const codeOnlyEnv = mcpJson.mcpServers[serviceName].env || {};
      assert.equal(codeOnlyEnv.AGYRS_MAX_INLINE_BYTES, "9800");
      assert.deepEqual(
        Object.keys(codeOnlyEnv).filter((k) => k.startsWith("AGYRS_SHELL_")),
        [],
        `Windows -SkipShell mcp_config.json must not contain AGYRS_SHELL_* env vars: ${JSON.stringify(codeOnlyEnv)}`,
      );
    }

    const { raw: hooksRaw, parsed: hooksJson } = readJsonNoBom(hooksConfigPath);
    assert.ok(!hooksRaw.includes("__AGYRS_BIN_CMD__"), "Unrendered __AGYRS_BIN_CMD__ placeholder");
    assert.equal(
      hooksJson["agyrs-snapshot"].SessionStart[0].command,
      `"${targetBin}" session-start`,
      "Spaced binary path must be quoted inside hooks.json command",
    );

    assert.equal(
      hooksJson["agyrs-snapshot"].PostToolUse,
      undefined,
      "Default hooks.json must omit synchronous PostToolUse hook",
    );

    // 3. Upgrade preserves custom user configs & customized rules, removes stale skills/rules,
    //    and on Windows hot-swaps the binary even while an old MCP process locks it.
    const customMcp = JSON.stringify({ ...mcpJson, customUserConfig: true, marker: "keep-mcp" }, null, 2);
    const customHooks = JSON.stringify({ customUserHooks: true, marker: "keep-hooks" }, null, 2);
    const customRule = "# Custom User Rules\nKeep my local tool routing preferences.\n";
    fs.writeFileSync(mcpConfigPath, customMcp, "utf8");
    fs.writeFileSync(hooksConfigPath, customHooks, "utf8");
    fs.writeFileSync(targetRulesPath, customRule, "utf8");

    const staleSkillDir = path.join(pluginDir, "skills", "stale-obsolete-skill");
    const staleRulePath = path.join(pluginDir, "rules", "STALE_RULE.md");
    fs.mkdirSync(staleSkillDir, { recursive: true });
    fs.writeFileSync(path.join(staleSkillDir, "SKILL.md"), "# stale\n", "utf8");
    fs.writeFileSync(staleRulePath, "# stale\n", "utf8");

    let lockedHotSwapTested = false;
    if (process.platform === "win32") {
      lockHolder = await spawnLockedMcpProcess(targetBin, ["mcp"]);
      lockedHotSwapTested = true;
    }

    const upgradeOut = runSyncScript({ repoRoot, pluginDir, binPath, skipShell: true });

    const { parsed: customRuleManifest } = readJsonNoBom(installManifestPath);
    assert.equal(
      customRuleManifest.rules_customized,
      true,
      "Manifest must record rules_customized=true when preserving user-edited AGENTS.md",
    );
    const customVerifyRaw = execFileSync(
      process.execPath,
      [verifyScript, "--plugin-dir", pluginDir, "--mode", "code-only", "--check-source", "--json"],
      { cwd: repoRoot, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    );
    const customVerify = JSON.parse(customVerifyRaw);
    assert.equal(
      customVerify.ok,
      true,
      `Install verify must allow preserved customized rules: ${customVerifyRaw}`,
    );
    assert.ok(
      customVerify.warnings.some((w) => w.includes("rules_customized=true")),
      `Expected custom rule warning in verify output: ${customVerifyRaw}`,
    );

    // Re-syncing with -SkipRules / --skip-rules must keep rules_customized=true.
    runSyncScript({ repoRoot, pluginDir, binPath, skipShell: true, skipRules: true });
    const { parsed: skipRulesManifest } = readJsonNoBom(installManifestPath);
    assert.equal(
      skipRulesManifest.rules_customized,
      true,
      "-SkipRules / --skip-rules must preserve rules_customized=true for existing customized rules",
    );
    const skipRulesVerifyRaw = execFileSync(
      process.execPath,
      [verifyScript, "--plugin-dir", pluginDir, "--mode", "code-only", "--check-source", "--json"],
      { cwd: repoRoot, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    );
    assert.equal(JSON.parse(skipRulesVerifyRaw).ok, true);

    assert.equal(
      fs.readFileSync(mcpConfigPath, "utf8"),
      customMcp,
      "Upgrade without force-templates must preserve existing mcp_config.json",
    );
    assert.equal(
      fs.readFileSync(hooksConfigPath, "utf8"),
      customHooks,
      "Upgrade without force-templates must preserve existing hooks.json",
    );
    assert.equal(
      fs.readFileSync(targetRulesPath, "utf8"),
      customRule,
      "Upgrade without force-rules must preserve locally customized rules/AGENTS.md",
    );
    assert.ok(
      upgradeOut.includes("Preserving customized rule: AGENTS.md"),
      `Expected customized rule preservation message, got:\n${upgradeOut}`,
    );
    assert.equal(fs.existsSync(staleSkillDir), false, "Upgrade must remove stale skill directory");
    assert.equal(fs.existsSync(staleRulePath), false, "Upgrade must remove stale rule file");

    if (lockHolder) {
      const binEntries = fs.readdirSync(path.join(pluginDir, "bin"));
      assert.ok(
        binEntries.some((name) => name.startsWith("agyrs.exe.old.")),
        `Expected locked previous binary backup in bin/, saw: ${binEntries.join(", ")}`,
      );
      await stopChild(lockHolder);
      lockHolder = null;
    }

    // 4. Force-templates + force-rules overwrites custom configs/rules and cleans up prior Windows `.old.*` backups.
    runSyncScript({
      repoRoot,
      pluginDir,
      binPath,
      skipShell: true,
      forceTemplates: true,
      forceRules: true,
    });

    const { parsed: reRenderedMcp } = readJsonNoBom(mcpConfigPath);
    assert.equal(reRenderedMcp.mcpServers[serviceName].command, targetBin);
    const { parsed: reRenderedHooks } = readJsonNoBom(hooksConfigPath);
    assert.equal(
      reRenderedHooks["agyrs-snapshot"].SessionStart[0].command,
      `"${targetBin}" session-start`,
    );
    assert.equal(
      fs.readFileSync(targetRulesPath, "utf8"),
      codeOnlyRuleRaw,
      "force-rules must restore rules/AGENTS.md to the repository default",
    );

    if (process.platform === "win32") {
      const binEntriesAfter = fs.readdirSync(path.join(pluginDir, "bin"));
      assert.equal(
        binEntriesAfter.some((name) => name.startsWith("agyrs.exe.old.")),
        false,
        `Stale .old.* binaries should be cleaned on subsequent sync, saw: ${binEntriesAfter.join(", ")}`,
      );
    }

    // 5. Simulated prebuilt release archive (no Cargo.toml):
    //    auto-detects the sibling binary, resolves relative paths
    //    (including spaces & [brackets]), and auto-upgrades unmodified default rules.
    const releasePkgDir = path.join(baseTmp, "release-pkg");
    fs.mkdirSync(releasePkgDir, { recursive: true });
    const pkgSiblingBin = path.join(releasePkgDir, binName);
    fs.copyFileSync(binPath, pkgSiblingBin);
    if (process.platform !== "win32") {
      fs.chmodSync(pkgSiblingBin, 0o755);
    }
    fs.copyFileSync(path.join(repoRoot, "LICENSE"), path.join(releasePkgDir, "LICENSE"));
    for (const dirName of ["plugin", "skills", "scripts"]) {
      fs.cpSync(path.join(repoRoot, dirName), path.join(releasePkgDir, dirName), { recursive: true });
    }
    assert.equal(
      fs.existsSync(path.join(releasePkgDir, "Cargo.toml")),
      false,
      "Simulated release package must not contain Cargo.toml",
    );

    const callerCwd = path.join(baseTmp, "caller-workdir");
    fs.mkdirSync(callerCwd, { recursive: true });
    const relPluginDir = path.join("nested", "rel [v1] plugin");
    const expectedAbsPluginDir = path.resolve(callerCwd, relPluginDir);
    const expectedAbsBin = path.join(expectedAbsPluginDir, "bin", binName);

    const releaseInstallOut = runSyncScript({
      repoRoot: releasePkgDir,
      cwd: callerCwd,
      pluginDir: relPluginDir,
      binPath: "",
      skipChecks: false,
    });
    assert.ok(
      releaseInstallOut.includes("Auto-detected prebuilt binary"),
      `Expected sibling binary auto-detection message, got:\n${releaseInstallOut}`,
    );
    assert.ok(fs.existsSync(expectedAbsBin), `Missing auto-detected installed binary: ${expectedAbsBin}`);
    assert.ok(
      fs.existsSync(path.join(expectedAbsPluginDir, "assets", "logo.svg")),
      "Assets copy must work for paths containing [brackets] and spaces",
    );

    const { parsed: relMcp } = readJsonNoBom(path.join(expectedAbsPluginDir, "mcp_config.json"));
    assert.equal(
      relMcp.mcpServers[serviceName].command,
      expectedAbsBin,
      "Relative pluginDir must resolve to absolute command path in mcp_config.json",
    );
    if (process.platform === "win32") {
      assert.equal(fs.existsSync(path.join(expectedAbsPluginDir, "bin", "agyrs-shell.exe")), false);
      assert.deepEqual(Object.keys(relMcp.mcpServers), ["agyrs"]);
    }
    const { parsed: relHooks } = readJsonNoBom(path.join(expectedAbsPluginDir, "hooks.json"));
    assert.equal(
      relHooks["agyrs-snapshot"].SessionStart[0].command,
      `"${expectedAbsBin}" session-start`,
    );

    // Unmodified default rule auto-upgrades cleanly when upstream package rule updates.
    const ruleFileInPkg =
      process.platform === "win32" ? "AGENTS.windows.md" : "AGENTS.unix.md";
    const basePkgRuleRaw = fs.readFileSync(
      path.join(releasePkgDir, "plugin", "rules", ruleFileInPkg),
      "utf8",
    );
    const updatedRuleV2 = `${basePkgRuleRaw}\n<!-- upgraded-rule-v2 -->\n`;
    fs.writeFileSync(
      path.join(releasePkgDir, "plugin", "rules", ruleFileInPkg),
      updatedRuleV2,
      "utf8",
    );
    const ruleAutoUpgradeOut = runSyncScript({
      repoRoot: releasePkgDir,
      cwd: callerCwd,
      pluginDir: relPluginDir,
      binPath: "",
      skipChecks: false,
    });
    assert.ok(
      ruleAutoUpgradeOut.includes("Upgrading unmodified default rule: AGENTS.md"),
      `Expected unmodified default rule auto-upgrade message, got:\n${ruleAutoUpgradeOut}`,
    );
    assert.equal(
      fs.readFileSync(path.join(expectedAbsPluginDir, "rules", "AGENTS.md"), "utf8"),
      updatedRuleV2,
      "Unmodified default rule should auto-upgrade without force-rules",
    );

    // On Unix, verify missing option values fail cleanly with exit code 2 (not unbound $2).
    if (process.platform !== "win32") {
      const shScript = path.join(repoRoot, "scripts", "install-plugin.sh");
      for (const flag of ["--plugin-dir", "--binary"]) {
        let missingErr = null;
        try {
          execFileSync("bash", [shScript, flag], {
            cwd: repoRoot,
            encoding: "utf8",
            stdio: ["ignore", "pipe", "pipe"],
          });
        } catch (err) {
          missingErr = err;
        }
        assert.ok(missingErr, `Expected ${flag} with missing value to fail`);
        assert.equal(missingErr.status, 2, `Expected exit 2 for missing ${flag} value`);
        assert.ok(
          String(missingErr.stderr || "").includes(`requires a non-empty`),
          `Expected friendly missing-value message for ${flag}, got: ${missingErr.stderr}`,
        );
      }
    }

    // 6. Windows copy-failure fault injection: when Copy-Item throws while replacing an active
    //    binary, sync-plugin.ps1 catch block must restore the renamed .old.* backup to targetBin.
    let rollbackFaultInjected = false;
    if (process.platform === "win32") {
      const originalHash = sha256File(targetBin);
      const lockedSourceExe = path.join(baseTmp, "unreadable-source.exe");
      fs.writeFileSync(lockedSourceExe, "corrupted-locked-payload", "utf8");

      sourceLockHolder = await spawnExclusiveFileLockWindows(lockedSourceExe);

      let copyErr = null;
      try {
        runSyncScript({ repoRoot, pluginDir, binPath: lockedSourceExe, skipShell: true });
      } catch (err) {
        copyErr = err;
      } finally {
        await stopChild(sourceLockHolder);
        sourceLockHolder = null;
      }

      assert.ok(copyErr, "Expected sync-plugin.ps1 to fail when source binary is exclusively locked");
      assert.notEqual(copyErr.status, 0, "Expected non-zero exit code on binary copy failure");
      assert.ok(fs.existsSync(targetBin), "Catch rollback must restore target binary after copy failure");
      assert.equal(
        sha256File(targetBin),
        originalHash,
        "Restored binary after copy failure must match pre-failure backup byte-for-byte",
      );
      const binEntriesAfterRollback = fs.readdirSync(path.join(pluginDir, "bin"));
      assert.equal(
        binEntriesAfterRollback.some((name) => name.startsWith("agyrs.exe.old.")),
        false,
        `Rollback must move .old.* backup back to targetBin with no backup left behind, saw: ${binEntriesAfterRollback.join(", ")}`,
      );
      const verOut = execFileSync(targetBin, ["--version"], {
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
      });
      assert.match(verOut.trim(), /^agyrs \d+\.\d+\.\d+$/);
      rollbackFaultInjected = true;
    }

    // 7. Unified Windows install, filtered upgrade, locked old executable and installer verification.
    let windowsUnifiedTested = false;
    let shellLockHolder = null;
    if (process.platform === "win32") {
      try {
        const repoWinRuleRaw = fs.readFileSync(
          path.join(repoRoot, "plugin", "rules", "AGENTS.windows.md"),
          "utf8",
        );
        const repoShellSkillRaw = fs.readFileSync(
          path.join(repoRoot, "skills", "agyrs-shell", "SKILL.md"),
          "utf8",
        );

        const unifiedDir = path.join(baseTmp, "agyrs $& $$ unified dir");
        const unifiedCodeBin = path.join(unifiedDir, "bin", "agyrs.exe");
        const unifiedShellBin = path.join(unifiedDir, "bin", "agyrs-shell.exe");
        const unifiedMcpPath = path.join(unifiedDir, "mcp_config.json");
        const unifiedSkillPath = path.join(unifiedDir, "skills", "agyrs-shell", "SKILL.md");
        const unifiedRulePath = path.join(unifiedDir, "rules", "AGENTS.md");

        runSyncScript({
          repoRoot,
          pluginDir: unifiedDir,
          binPath,
        });

        assert.ok(fs.existsSync(unifiedCodeBin), "Missing unified agyrs.exe");
        assert.equal(fs.existsSync(unifiedShellBin), false, "Only agyrs.exe is delivered");
        assert.equal(
          fs.readFileSync(unifiedSkillPath, "utf8"),
          repoShellSkillRaw,
          "Unified bundle should sync skills/agyrs-shell/SKILL.md",
        );
        assert.equal(
          fs.readFileSync(unifiedRulePath, "utf8"),
          repoWinRuleRaw,
          "Unified bundle should install plugin/rules/AGENTS.windows.md into rules/AGENTS.md",
        );

        const { parsed: unifiedMcp } = readJsonNoBom(unifiedMcpPath);
        assert.equal(unifiedMcp.mcpServers.agyrs.command, unifiedCodeBin);
        assert.deepEqual(Object.keys(unifiedMcp.mcpServers), ["agyrs"]);
        const server = unifiedMcp.mcpServers.agyrs;
        assert.equal(server.args.includes("--tools"), false, `Default unified install should omit redundant --tools list: ${JSON.stringify(server.args)}`);
        assert.equal(server.args.includes("--eager-tools"), false, `Default unified install should omit redundant --eager-tools list: ${JSON.stringify(server.args)}`);
        const defaultSchema = JSON.parse(execFileSync(unifiedCodeBin, ["schema"], { encoding: "utf8" }));
        assert.equal(defaultSchema.tools.length, 14);
        assert.ok(server.args.includes("--hot-reload"), `Unified install must enable --hot-reload by default: ${JSON.stringify(server.args)}`);
        assert.ok(server.args.includes("--ipc"), `Unified install must enable --ipc by default: ${JSON.stringify(server.args)}`);
        assert.deepEqual(Object.keys(server.tools).sort(), ["apply_edits", "batch_search", "exec"]);
        assert.equal(server.env.AGYRS_MAX_INLINE_BYTES, "9800");
        assert.equal(server.env.AGYRS_SHELL_COMPACT_DEFAULT, "1");
        assert.equal(server.env.AGYRS_SHELL_STRUCTURED_CONTENT, "0");
        assert.equal(server.env.AGYRS_SHELL_REQUIRE_CWD, "1");
        assert.equal(server.env.AGYRS_SHELL_DEFAULT_PREVIEW_BYTES, "9216");
        assert.equal(server.env.AGYRS_SHELL_SCRUB_ENV, undefined);

        // Verify unified dual-fingerprint manifest, sync-plugin -Verify, and tamper detection.
        const unifiedManifestPath = path.join(unifiedDir, ".install-manifest.json");
        assert.ok(fs.existsSync(unifiedManifestPath), "Missing unified .install-manifest.json");
        const { parsed: unifiedManifest } = readJsonNoBom(unifiedManifestPath);
        assert.equal(unifiedManifest.mode, "unified");
        assert.equal(unifiedManifest.binaries?.agyrs?.sha256, sha256File(unifiedCodeBin));
        assert.deepEqual(Object.keys(unifiedManifest.binaries), ["agyrs"]);
        assert.equal(unifiedManifest.binaries?.agyrs?.build_info?.name, "agyrs");

        const psExe = findWindowsShell();
        const verifySwitchOut = execFileSync(
          psExe,
          [
            "-NoProfile",
            ...(psExe === "powershell" ? ["-ExecutionPolicy", "Bypass"] : []),
            "-File",
            path.join(repoRoot, "scripts", "sync-plugin.ps1"),
            "-Verify",
            "-PluginDir",
            unifiedDir,
          ],
          { cwd: repoRoot, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
        );
        assert.ok(
          verifySwitchOut.includes("agyrs install verify PASSED"),
          `Expected sync-plugin.ps1 -Verify to pass, got:\n${verifySwitchOut}`,
        );

        const cliSkillInUnified = path.join(unifiedDir, "skills", "agyrs-cli", "SKILL.md");
        const origCliSkill = fs.readFileSync(cliSkillInUnified, "utf8");
        fs.writeFileSync(cliSkillInUnified, `${origCliSkill}\n<!-- tampered -->\n`, "utf8");
        let tamperErr = null;
        try {
          execFileSync(
            process.execPath,
            [verifyScript, "--plugin-dir", unifiedDir, "--json"],
            { cwd: repoRoot, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
          );
        } catch (err) {
          tamperErr = err;
        } finally {
          fs.writeFileSync(cliSkillInUnified, origCliSkill, "utf8");
        }
        assert.ok(tamperErr, "verify-install.mjs must fail when a synced skill is tampered");
        assert.notEqual(tamperErr.status, 0);
        const tamperReport = JSON.parse(String(tamperErr.stdout || "{}"));
        assert.equal(tamperReport.ok, false);
        assert.ok(
          tamperReport.errors.some((e) => e.includes("skills/agyrs-cli/SKILL.md")),
          `Expected tampered file path in verify errors: ${JSON.stringify(tamperReport.errors)}`,
        );
        assert.ok(
          tamperReport.errors.some((e) => e.includes("bundle_sha256 mismatch")),
          `Expected bundle_sha256 mismatch in verify errors: ${JSON.stringify(tamperReport.errors)}`,
        );

        // A real running image holds the old named binary while the migration retires it.
        fs.copyFileSync(binPath, unifiedShellBin);
        shellLockHolder = await spawnLockedMcpProcess(unifiedShellBin, ["--profile", "shell"]);
        const pinnedBash = path.join(baseTmp, "custom Git [x] $&", "bash.exe");
        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ marker: "preserve", mcpServers: {
          code: { command: unifiedCodeBin, args: ["--tools=batch_search,apply_edits", "--ipc"] },
          shell: { command: unifiedShellBin, args: ["--tools", "log_read,file_locks", "--eager-tools", "none"],
                   env: { AGYRS_SHELL_BASH: pinnedBash, AGYRS_SHELL_REQUIRE_CWD: "0" } },
          unrelated: { command: process.execPath }
        }}));
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        assert.equal(fs.existsSync(unifiedShellBin), false);
        assert.ok(fs.readdirSync(path.dirname(unifiedShellBin)).some((name) => name.startsWith("agyrs-shell.exe.old.")));
        const { parsed: migrated } = readJsonNoBom(unifiedMcpPath);
        assert.deepEqual(Object.keys(migrated.mcpServers).sort(), ["agyrs", "unrelated"]);
        assert.equal(migrated.marker, "preserve");
        assert.equal(migrated.mcpServers.unrelated.command, process.execPath);
        const merged = migrated.mcpServers.agyrs;
        assert.equal(merged.env.AGYRS_BASH, pinnedBash);
        assert.equal(merged.env.AGYRS_SHELL_BASH, undefined);
        assert.equal(merged.env.AGYRS_SHELL_REQUIRE_CWD, "0");
        assert.ok(merged.args.includes("--ipc"));
        assert.equal(merged.args[merged.args.indexOf("--tools") + 1], "batch_search,apply_edits,log_read");
        assert.deepEqual(Object.keys(merged.tools).sort(), ["apply_edits", "batch_search"]);
        const selectedSchema = JSON.parse(execFileSync(unifiedCodeBin, [
          "schema", "--tools", merged.args[merged.args.indexOf("--tools") + 1],
        ], { encoding: "utf8" }));
        assert.deepEqual(selectedSchema.tools.map((tool) => tool.name).sort(),
          ["apply_edits", "batch_search", "log_read"]);
        await stopChild(shellLockHolder);
        shellLockHolder = null;

        // Subsequent sync cleans stale agyrs-shell.exe.old.* and keeps unified skills & rules intact.
        runSyncScript({
          repoRoot,
          pluginDir: unifiedDir,
          binPath,
        });
        assert.equal(fs.readFileSync(unifiedSkillPath, "utf8"), repoShellSkillRaw);
        assert.equal(fs.readFileSync(unifiedRulePath, "utf8"), repoWinRuleRaw);
        const unifiedBinAfter = fs.readdirSync(path.join(unifiedDir, "bin"));
        assert.equal(
          unifiedBinAfter.some((name) => name.startsWith("agyrs-shell.exe.old.")),
          false,
          `Stale agyrs-shell.exe.old.* should be cleaned on subsequent sync, saw: ${unifiedBinAfter.join(", ")}`,
        );

        // A previously unified install can also have CLI-only diagnostics in either CSV form,
        // and unmodified 16384 defaults + legacy default PostToolUse hooks auto-migrate cleanly.
        merged.args = ["--tools=batch_search,apply_edits,log_read,doctor", "--eager-tools", "batch_search,doctor", "--ipc"];
        merged.tools.doctor = { eager: true };
        merged.env.AGYRS_MAX_INLINE_BYTES = "16384";
        merged.env.AGYRS_SHELL_DEFAULT_PREVIEW_BYTES = "16384";
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(migrated));
        const unifiedHooksPath = path.join(unifiedDir, "hooks.json");
        const legacyHooksCmd = unifiedCodeBin.includes(" ") ? `"${unifiedCodeBin}"` : unifiedCodeBin;
        fs.writeFileSync(
          unifiedHooksPath,
          JSON.stringify(
            {
              "agyrs-snapshot": {
                SessionStart: [{ type: "command", command: `${legacyHooksCmd} session-start`, timeout: 5 }],
                PostToolUse: [
                  {
                    matcher: "^(edit_file|write_file)$",
                    hooks: [{ type: "command", command: `${legacyHooksCmd} hook-post-tool`, timeout: 2 }],
                  },
                ],
              },
            },
            null,
            2,
          ) + "\n",
        );
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        const updatedUnified = readJsonNoBom(unifiedMcpPath).parsed;
        assert.deepEqual(updatedUnified.mcpServers.agyrs.args, [
          "--tools=batch_search,apply_edits,log_read", "--eager-tools", "batch_search", "--hot-reload", "--ipc",
        ]);
        assert.equal(updatedUnified.mcpServers.agyrs.tools.doctor, undefined);
        assert.equal(updatedUnified.mcpServers.agyrs.env.AGYRS_MAX_INLINE_BYTES, "9800");
        assert.equal(updatedUnified.mcpServers.agyrs.env.AGYRS_SHELL_DEFAULT_PREVIEW_BYTES, "9216");
        assert.equal(updatedUnified.mcpServers.unrelated.command, process.execPath);
        assert.equal(
          readJsonNoBom(unifiedHooksPath).parsed["agyrs-snapshot"].PostToolUse,
          undefined,
          "Unmodified previous default hooks.json with PostToolUse must auto-upgrade to SessionStart-only",
        );

        // Unknown or blank -ShellTools fails fast before mutating disk.
        for (const badTools of ["exec,totally_unknown_tool", " , "]) {
          let invalidToolErr = null;
          try {
            runSyncScript({
              repoRoot,
              pluginDir: unifiedDir,
              binPath,
              shellTools: badTools,
            });
          } catch (err) {
            invalidToolErr = err;
          }
          assert.ok(invalidToolErr, `Invalid -ShellTools (${badTools}) should fail fast`);
          assert.notEqual(invalidToolErr.status, 0);
        }

        // A profile change must preserve each repeatable directory option and its operand.
        const directoryArgs = ["--writable-dir", baseTmp, "--writable-dir", unifiedDir,
          "--read-only-dir", baseTmp, "--read-only-dir", unifiedDir];
        updatedUnified.mcpServers.agyrs.args.push(...directoryArgs);
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(updatedUnified));

        // A normal resync preserves the effective code-only profile in both the manifest and skills.
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath, skipShell: true });
        const codeOnlyConfig = fs.readFileSync(unifiedMcpPath, "utf8");
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        assert.equal(fs.readFileSync(unifiedMcpPath, "utf8"), codeOnlyConfig);
        assert.equal(readJsonNoBom(unifiedManifestPath).parsed.mode, "code-only");
        assert.equal(fs.existsSync(unifiedSkillPath), false);
        const codeOnlyTools = JSON.parse(codeOnlyConfig).mcpServers.agyrs.args;
        assert.ok(codeOnlyTools.includes("--hot-reload"));
        assert.deepEqual(codeOnlyTools.slice(-directoryArgs.length), directoryArgs);
        assert.deepEqual(codeOnlyTools.slice(0, 4), ["--profile", "code", "--tools", "batch_search,apply_edits"]);

        // Legacy code-only install (without mcpServers.shell) upgrades cleanly without injecting shell env vars.
        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ mcpServers: {
          code: { command: unifiedCodeBin, args: ["--tools", "batch_search,apply_edits,quick_outline"],
                  env: { AGYRS_MAX_INLINE_BYTES: "16384" } }
        }}));
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        const { parsed: legacyCodeOnly } = readJsonNoBom(unifiedMcpPath);
        assert.deepEqual(Object.keys(legacyCodeOnly.mcpServers), ["agyrs"]);
        assert.equal(legacyCodeOnly.mcpServers.agyrs.args[legacyCodeOnly.mcpServers.agyrs.args.indexOf("--profile") + 1], "code");
        assert.equal(legacyCodeOnly.mcpServers.agyrs.env.AGYRS_MAX_INLINE_BYTES, "9800");
        assert.equal(legacyCodeOnly.mcpServers.agyrs.env.AGYRS_SHELL_COMPACT_DEFAULT, undefined);
        assert.equal(legacyCodeOnly.mcpServers.agyrs.env.AGYRS_BASH, undefined);
        assert.equal(readJsonNoBom(unifiedManifestPath).parsed.mode, "code-only");

        // Legacy --read-only migration and subsequent --read-only resync strip mutating tools and eager entries.
        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ mcpServers: {
          code: { command: unifiedCodeBin, args: ["--read-only"],
                  tools: { batch_search: { eager: true }, apply_edits: { eager: true } } },
          shell: { command: unifiedShellBin, args: ["--tools", "exec,log_read", "--eager-tools", "exec"],
                   tools: { exec: { eager: true } } }
        }}));
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        const { parsed: migratedRo } = readJsonNoBom(unifiedMcpPath);
        const roArgs = migratedRo.mcpServers.agyrs.args;
        assert.ok(roArgs.includes("--read-only"), "Migrated config must retain --read-only");
        const roTools = roArgs[roArgs.indexOf("--tools") + 1].split(",");
        assert.equal(roTools.includes("apply_edits"), false);
        assert.equal(roTools.includes("exec"), false);
        assert.ok(roTools.includes("log_read"));
        assert.deepEqual(Object.keys(migratedRo.mcpServers.agyrs.tools || {}), ["batch_search"]);
        // Resync with --read-only and explicit -ShellTools containing a write tool still succeeds.
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath, shellTools: "exec,log_read" });
        const { parsed: resyncedRo } = readJsonNoBom(unifiedMcpPath);
        assert.ok(resyncedRo.mcpServers.agyrs.args.includes("--read-only"));
        assert.equal(
          resyncedRo.mcpServers.agyrs.args[resyncedRo.mcpServers.agyrs.args.indexOf("--tools") + 1].includes("exec"),
          false,
        );

        // Legacy dual-server migration deduplicates standalone flags (--ipc) while preserving repeatable directory pairs.
        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ mcpServers: {
          code: { command: unifiedCodeBin, args: ["--ipc", "--writable-dir", baseTmp, "--writable-dir", unifiedDir] },
          shell: { command: unifiedShellBin, args: ["--ipc", "--tools", "exec,log_read"] }
        }}));
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        const migratedDedupArgs = readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs.args;
        assert.equal(migratedDedupArgs.filter((a) => a === "--hot-reload").length, 1);
        assert.equal(migratedDedupArgs.filter((a) => a === "--ipc").length, 1);
        const dirStart = migratedDedupArgs.indexOf("--writable-dir");
        assert.ok(dirStart >= 0);
        assert.deepEqual(migratedDedupArgs.slice(dirStart, dirStart + 4), [
          "--writable-dir", baseTmp, "--writable-dir", unifiedDir
        ]);

        // Legacy unified mcp_config.json without --hot-reload auto-migrates --hot-reload while preserving custom args/env and emitting NOTICE for missing --ipc / 4096.
        const preHotReloadUnified = {
          mcpServers: {
            agyrs: {
              command: unifiedCodeBin,
              args: [
                "--profile",
                "all",
                "--tools",
                "batch_search,apply_edits,quick_outline,diff_impact,dep_graph,read_slices,checkpoint,exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill",
                "--eager-tools",
                "batch_search,apply_edits,exec",
              ],
              env: {
                AGYRS_MAX_INLINE_BYTES: "12000",
                AGYRS_SHELL_COMPACT_DEFAULT: "1",
                AGYRS_SHELL_STRUCTURED_CONTENT: "0",
                AGYRS_SHELL_REQUIRE_CWD: "1",
                AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: "4096",
              },
              tools: {
                batch_search: { eager: true },
                apply_edits: { eager: true },
                exec: { eager: true },
              },
            },
          },
        };
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(preHotReloadUnified, null, 2) + "\n", "utf8");
        const migratedHotOut = runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        const migratedHotDoc = readJsonNoBom(unifiedMcpPath).parsed;
        assert.ok(
          migratedHotDoc.mcpServers.agyrs.args.includes("--hot-reload"),
          `Expected auto-migrated --hot-reload in args: ${JSON.stringify(migratedHotDoc.mcpServers.agyrs.args)}`,
        );
        assert.equal(migratedHotDoc.mcpServers.agyrs.args.includes("--ipc"), false);
        assert.equal(migratedHotDoc.mcpServers.agyrs.env.AGYRS_MAX_INLINE_BYTES, "12000");
        assert.equal(migratedHotDoc.mcpServers.agyrs.env.AGYRS_SHELL_DEFAULT_PREVIEW_BYTES, "4096");
        assert.ok(migratedHotOut.includes("NOTICE:") && migratedHotOut.includes("--ipc") && migratedHotOut.includes("4096"));

        // Preserved unified mcp_config.json already carrying --hot-reload (missing --ipc and using legacy 4096 preview bytes)
        // must remain byte-for-byte untouched on disk without -ForceTemplates while emitting a non-destructive NOTICE.
        const staleUnifiedRaw =
          JSON.stringify(
            {
              mcpServers: {
                agyrs: {
                  ...preHotReloadUnified.mcpServers.agyrs,
                  args: [...preHotReloadUnified.mcpServers.agyrs.args, "--hot-reload"],
                },
              },
            },
            null,
            2,
          ) + "\n";
        fs.writeFileSync(unifiedMcpPath, staleUnifiedRaw, "utf8");
        const staleNoticeOut = runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        assert.equal(
          fs.readFileSync(unifiedMcpPath, "utf8"),
          staleUnifiedRaw,
          "Preserved legacy unified mcp_config.json must not be overwritten without -ForceTemplates",
        );
        assert.ok(
          staleNoticeOut.includes("NOTICE:") &&
            staleNoticeOut.includes("--ipc") &&
            staleNoticeOut.includes("4096") &&
            staleNoticeOut.includes("9216") &&
            staleNoticeOut.includes("-ForceTemplates"),
          `Expected non-destructive upgrade NOTICE for missing --ipc and 4096 preview bytes, got:\n${staleNoticeOut}`,
        );

        // AGYRS_HOT_RELOAD=0 opt-out keeps args free of --hot-reload across syncs.
        const optOutRaw =
          JSON.stringify(
            {
              mcpServers: {
                agyrs: {
                  ...preHotReloadUnified.mcpServers.agyrs,
                  args: [...preHotReloadUnified.mcpServers.agyrs.args, "--ipc"],
                  env: {
                    ...preHotReloadUnified.mcpServers.agyrs.env,
                    AGYRS_HOT_RELOAD: "0",
                    AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: "9216",
                  },
                },
              },
            },
            null,
            2,
          ) + "\n";
        fs.writeFileSync(unifiedMcpPath, optOutRaw, "utf8");
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        assert.equal(readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs.args.includes("--hot-reload"), false);

        // Adding AGYRS_HOT_RELOAD=0 to an existing --hot-reload config strips --hot-reload cleanly on sync.
        const optOutStripRaw =
          JSON.stringify(
            {
              mcpServers: {
                agyrs: {
                  ...preHotReloadUnified.mcpServers.agyrs,
                  args: [...preHotReloadUnified.mcpServers.agyrs.args, "--hot-reload", "--ipc"],
                  env: {
                    ...preHotReloadUnified.mcpServers.agyrs.env,
                    AGYRS_HOT_RELOAD: "0",
                    AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: "9216",
                  },
                },
              },
            },
            null,
            2,
          ) + "\n";
        fs.writeFileSync(unifiedMcpPath, optOutStripRaw, "utf8");
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        const strippedOptOutDoc = readJsonNoBom(unifiedMcpPath).parsed;
        assert.equal(
          strippedOptOutDoc.mcpServers.agyrs.args.includes("--hot-reload"),
          false,
          `AGYRS_HOT_RELOAD=0 must strip existing --hot-reload from args: ${JSON.stringify(strippedOptOutDoc.mcpServers.agyrs.args)}`,
        );
        assert.ok(
          strippedOptOutDoc.mcpServers.agyrs.args.includes("--ipc"),
          `Stripping --hot-reload must preserve other args: ${JSON.stringify(strippedOptOutDoc.mcpServers.agyrs.args)}`,
        );
        assert.equal(strippedOptOutDoc.mcpServers.agyrs.env.AGYRS_HOT_RELOAD, "0");

        // Up-to-date unified mcp_config.json must not emit the upgrade NOTICE.
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath, forceTemplates: true });
        const freshResyncOut = runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath });
        assert.equal(
          freshResyncOut.includes("NOTICE:"),
          false,
          `Up-to-date unified mcp_config.json should not emit upgrade NOTICE, got:\n${freshResyncOut}`,
        );

        // Opt-in -ScrubEnv and -PreserveEnv configure AGYRS_SHELL_SCRUB_ENV / AGYRS_SHELL_PRESERVE_ENV cleanly,
        // while -PreserveEnv without -ScrubEnv fails fast.
        let preserveWithoutScrubErr = null;
        try {
          runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath, preserveEnv: "GH_TOKEN" });
        } catch (err) {
          preserveWithoutScrubErr = err;
        }
        assert.ok(preserveWithoutScrubErr, "-PreserveEnv without -ScrubEnv should fail fast");
        runSyncScript({
          repoRoot,
          pluginDir: unifiedDir,
          binPath,
          scrubEnv: true,
          preserveEnv: "GH_TOKEN, OPENAI_API_KEY, GH_TOKEN",
        });
        const scrubbedMcp = readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs;
        assert.equal(scrubbedMcp.env.AGYRS_SHELL_SCRUB_ENV, "1");
        assert.equal(scrubbedMcp.env.AGYRS_SHELL_PRESERVE_ENV, "GH_TOKEN,OPENAI_API_KEY");
        assert.equal(scrubbedMcp.args.includes("--tools"), false);

        // -ScrubEnv:$false removes AGYRS_SHELL_SCRUB_ENV and AGYRS_SHELL_PRESERVE_ENV cleanly.
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath, scrubEnv: false });
        const unscrubbedMcp = readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs;
        assert.equal(unscrubbedMcp.env.AGYRS_SHELL_SCRUB_ENV, undefined);
        assert.equal(unscrubbedMcp.env.AGYRS_SHELL_PRESERVE_ENV, undefined);

        // Existing code-only profile rejects -ScrubEnv / -PreserveEnv instead of silently ignoring them.
        runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath, skipShell: true });
        for (const badOpts of [{ scrubEnv: true }, { preserveEnv: "GH_TOKEN" }]) {
          let codeOnlyScrubErr = null;
          try {
            runSyncScript({ repoRoot, pluginDir: unifiedDir, binPath, ...badOpts });
          } catch (err) {
            codeOnlyScrubErr = err;
          }
          assert.ok(codeOnlyScrubErr, `Existing code-only profile should reject ${JSON.stringify(badOpts)}`);
        }

        windowsUnifiedTested = true;
      } finally {
        await stopChild(shellLockHolder);
      }
    }

    return {
      ok: true,
      platform: process.platform,
      lockedHotSwapTested,
      customRulesProtected: true,
      releaseAutoDetectTested: true,
      rollbackFaultInjected,
      windowsUnifiedTested,
      elapsedMs: +(performance.now() - t0).toFixed(1),
    };
  } finally {
    await stopChild(lockHolder);
    await stopChild(sourceLockHolder);
    fs.rmSync(baseTmp, { recursive: true, force: true });
  }
}
