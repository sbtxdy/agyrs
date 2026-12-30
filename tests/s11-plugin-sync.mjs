import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import crypto from "node:crypto";
import { once } from "node:events";
import fs from "node:fs";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { createInterface } from "node:readline";
import { buildIsolatedEnv } from "./sandbox-env.mjs";
import { NativeStdioMcpClient, toolText } from "./shell-blackbox/client.mjs";
import { checkSyncDestinations, checkSyncRecovery } from "./s11-sync-recovery.mjs";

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
  shell,
  repoRoot,
  cwd = repoRoot,
  pluginDir,
  codexDir = "",
  hostTarget = "Antigravity",
  marketOnly = false,
  binPath = "",
  shellTools = "",
  shellEagerTools = "",
  toolLoading = "",
  readPreviewLines,
  shellBashPath = "",
  scrubEnv = undefined,
  preserveEnv = "",
  skipShell = false,
  skipChecks = true,
  skipRules = false,
  dryRun = false,
  verify = false,
  forceTemplates = false,
  forceRules = false,
  env,
}) {
  assert.ok(env, "runSyncScript must receive an explicit sandboxed env");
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
  if (hostTarget) args.push("-HostTarget", hostTarget);
  if (marketOnly) args.push("-InstallCodex:$false");
  if (codexDir) args.push("-CodexDir", codexDir);
  if (shellTools) {
    args.push("-ShellTools", shellTools);
  }
  if (shellEagerTools) {
    args.push("-ShellEagerTools", shellEagerTools);
  }
  if (toolLoading) args.push("-ToolLoading", toolLoading);
  if (readPreviewLines !== undefined) args.push("-ReadPreviewLines", String(readPreviewLines));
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
  if (verify) args.push("-Verify");
  if (forceTemplates) args.push("-ForceTemplates");
  if (forceRules) args.push("-ForceRules");
  const stdout = execFileSync(shell, args, {
    cwd,
    env,
    encoding: "utf8",
    timeout: 60_000,
    stdio: ["ignore", "pipe", "pipe"],
  });
  return stdout;
}

function createSyncRunner(isolatedEnv) {
  const shell = findWindowsShell();
  return (opts, session = {}) => runSyncScript({ ...opts, shell, env: { ...isolatedEnv, ...session } });
}

function sha256File(filePath) {
  return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function readManagedRule(dir) {
  const file = path.join(dir, "rules/AGENTS.md");
  assert.equal(fs.readFileSync(path.join(dir, ".rules-sha256"), "utf8"), `${sha256File(file)}  AGENTS.md\n`);
  assert.equal(readJsonNoBom(path.join(dir, ".install-manifest.json")).parsed.rules_customized, false);
  return fs.readFileSync(file, "utf8");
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

export function spawnExclusiveFileLockWindows(filePath, env) {
  assert.ok(env, "spawnExclusiveFileLockWindows must receive an explicit sandboxed env");
  const shell = findWindowsShell();
  const cmd = [
    "$fs = [System.IO.File]::Open($env:AGYRS_LOCK_PATH, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)",
    "try { [Console]::Out.WriteLine('LOCKED'); [Console]::Out.Flush(); [void][Console]::In.ReadLine() } finally { $fs.Dispose() }",
  ].join("; ");
  return new Promise((resolve, reject) => {
    const child = spawn(shell, ["-NoProfile", "-Command", cmd], {
      env: { ...env, AGYRS_LOCK_PATH: filePath },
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

function spawnLockedMcpProcess(exePath, args = [], env = undefined) {
  return new Promise((resolve, reject) => {
    const child = spawn(exePath, args, {
      env,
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
      if (settled) return;
      buf += chunk;
      const nl = buf.indexOf("\n");
      if (nl !== -1) {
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

async function assertMcpStillServing(child) {
  const replies = createInterface({ input: child.stdout });
  try {
    const result = once(replies, "line", { signal: AbortSignal.timeout(15_000) });
    child.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n');
    child.stdin.write('{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n');
    const [reply] = await result;
    const message = JSON.parse(reply);
    assert.equal(message.id, 2);
    assert.ok(message.result.tools.some(tool => tool.name === "batch_search"));
  } finally {
    replies.close();
  }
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

export async function workspaceProtectionSync({ repoRoot, binPath, baseTmp }) {
  const host = path.join(baseTmp, "workspace protection");
  const pluginDir = path.join(host, "plugin");
  const config = path.join(pluginDir, "mcp_config.json");
  const workspace = path.join(host, "configured root");
  const override = path.join(host, "explicit root");
  const env = buildIsolatedEnv(path.join(host, "state"), {
    HOME: host, USERPROFILE: host, CODEX_HOME: path.join(host, "codex"),
    AGYRS_WORKSPACE: null, AGYRS_READ_ONLY_DIRS: null, AGYRS_WRITABLE_DIRS: null,
  });
  const runSync = createSyncRunner(env);
  fs.mkdirSync(pluginDir);
  fs.copyFileSync(path.join(repoRoot, "plugin/plugin.json"), path.join(pluginDir, "plugin.json"));
  // Both the host and the project contain this directory. A lost root still allows startup.
  for (const dir of [host, workspace, override]) {
    fs.mkdirSync(path.join(dir, "protected"), { recursive: true });
    fs.writeFileSync(path.join(dir, "protected/subject.txt"), "original");
    fs.writeFileSync(path.join(dir, "subject.txt"), "original");
  }
  for (const { forceTemplates, cliRoot, cwd } of [
    { forceTemplates: false },
    { forceTemplates: true, cliRoot: override },
    { forceTemplates: true },
    { forceTemplates: true, cwd: workspace },
  ]) {
    const args = ["--ipc", "--read-only-dir", "protected"];
    if (cliRoot) args.push("--workspace", cliRoot);
    const agyrs = {
      command: path.join(pluginDir, "bin/agyrs.exe"), args, cwd,
      env: cwd ? {} : { AGYRS_WORKSPACE: workspace },
    };
    fs.writeFileSync(config, JSON.stringify({ mcpServers: { agyrs } }));
    runSync({ repoRoot, pluginDir, binPath, forceTemplates });
    const server = readJsonNoBom(config).parsed.mcpServers.agyrs;
    const client = new NativeStdioMcpClient({ name: "Antigravity", version: "1" }, { timeoutMs: 15_000 });
    try {
      await client.connect({ cwd: host, ...server, env: { ...env, ...server.env } });
      const preview = file => client.callTool({ name: "apply_edits", arguments: {
        cwd: cliRoot ?? workspace, dry_run: true,
        edits: [{ path: file, hunks: [{ target: "original", replacement: "edited" }] }],
      } });
      const scenario = `forceTemplates=${forceTemplates}, root=${cliRoot ?? workspace}, cwd=${cwd ?? host}`;
      const allowed = await preview("subject.txt");
      assert.ok(!allowed.isError, `${scenario}: ${toolText(allowed)}`);
      const denied = await preview("protected/subject.txt");
      assert.equal(denied.isError, true, `${scenario}: ${toolText(denied)}`);
      assert.match(toolText(denied), /read-only directory/);
    } finally {
      await client.close();
    }
  }
}

export function readPreviewSync({ repoRoot, binPath, baseTmp, runVerifyInstall }) {
  const root = path.join(baseTmp, "read preview");
  const state = path.join(root, "state");
  const pluginDir = path.join(root, "preview $& $$ plugin");
  const bin = path.join(pluginDir, "bin", "agyrs.exe");
  const hooks = path.join(pluginDir, "hooks.json");
  const manifest = path.join(pluginDir, ".install-manifest.json");
  const previewEnv = buildIsolatedEnv(state, {
    HOME: root, USERPROFILE: root, APPDATA: state, CODEX_HOME: path.join(state, "codex"),
  });
  const runSync = createSyncRunner(previewEnv);
  const verifyInstall = () =>
    runVerifyInstall(["--plugin-dir", pluginDir, "--mode", "code-only", "--json"], previewEnv);
  const sync = (readPreviewLines, opts = {}) => runSync({
    repoRoot, pluginDir, binPath, readPreviewLines, skipShell: true, ...opts,
  });
  for (const invalid of ["-1", "1.5", "1 --unexpected", "18446744073709551616"]) {
    assert.throws(() => sync(invalid, { dryRun: true }), error =>
      error.status !== 0 && /ReadPreviewLines requires a positive decimal integer/.test(error.stderr));
  }
  assert.throws(() => sync(150, { hostTarget: "Codex", skipShell: false, dryRun: true }), /only to Antigravity/);
  const dryRun = sync(150, { hostTarget: null, skipShell: false, dryRun: true });
  assert.match(dryRun, /\[DryRun\] Antigravity read_file preview: -ReadPreviewLines 150/);
  assert.doesNotMatch(dryRun, /Would install and verify the Codex plugin/);
  assert.equal(fs.existsSync(pluginDir), false);
  sync(150);
  const { raw, parsed } = readJsonNoBom(hooks);
  const quotedBin = `"${bin}"`;
  const base = fs.readFileSync(path.join(repoRoot, "plugin", "hooks.template.json"), "utf8")
    .replaceAll("__AGYRS_BIN_CMD__", () => JSON.stringify(quotedBin).slice(1, -1));
  assert.deepEqual(parsed, {
    ...JSON.parse(base),
    "agyrs-read-preview": { PostToolUse: [{
      matcher: "^read_file$",
      hooks: [{ type: "command", command: `${quotedBin} hook-post-tool --preview-lines 150`, timeout: 5 }],
    }] },
  });
  assert.match(sync(150, { verify: true }), /Verified Antigravity read_file preview/);
  assert.equal(JSON.parse(verifyInstall()).ok, true);
  for (const [label, mutated, pattern] of [
    [
      "unrendered placeholder",
      raw.replace("--preview-lines 150", "--preview-lines __AGYRS_READ_PREVIEW_LINES__"),
      /__AGYRS_READ_PREVIEW_LINES__/,
    ],
    [
      "zero preview limit",
      raw.replace("--preview-lines 150", "--preview-lines 0"),
      /hook-post-tool --preview-lines <positive integer>/,
    ],
    [
      "wrong matcher",
      raw.replace('"matcher": "^read_file$"', '"matcher": "read_file"'),
      /requires matcher '\^read_file\$'/,
    ],
  ]) {
    fs.writeFileSync(hooks, mutated);
    let failed = false;
    try {
      verifyInstall();
    } catch (err) {
      failed = true;
      const report = JSON.parse(err.stdout || "{}");
      assert.equal(report.ok, false, `${label} must fail verify-install`);
      assert.ok(
        (report.errors || []).some(msg => pattern.test(msg)),
        `${label} missing expected error: ${JSON.stringify(report.errors)}`,
      );
    }
    assert.ok(failed, `verify-install must reject ${label}`);
  }
  fs.writeFileSync(hooks, raw);
  assert.throws(() => sync(0, { verify: true }), /read_file preview mismatch/);
  sync(undefined);
  assert.equal(readJsonNoBom(hooks).raw, raw);
  assert.equal(readJsonNoBom(manifest).parsed.hooks_customized, false);
  const crlf = text => text.replace(/\r?\n/g, "\r\n");
  fs.writeFileSync(hooks, crlf(raw));
  sync(80);
  assert.equal(readJsonNoBom(hooks).raw, crlf(raw).replace("--preview-lines 150", "--preview-lines 80"));
  sync(0);
  assert.equal(readJsonNoBom(hooks).raw, crlf(base));
  assert.match(sync(0, { verify: true }), /Verified Antigravity read_file preview/);
  sync(150);
  assert.equal(readJsonNoBom(hooks).raw, crlf(raw));
  const custom = raw.replace("hook-pre-tool", "hook-pre-tool --custom");
  fs.writeFileSync(hooks, custom);
  const priorManifest = sha256File(manifest);
  for (const opts of [{ dryRun: true }, { forceTemplates: true }, { verify: true }]) {
    assert.throws(() => sync(0, opts), /Custom hooks.json preserved/);
    assert.equal(readJsonNoBom(hooks).raw, custom);
    assert.equal(sha256File(manifest), priorManifest);
  }
}

/**
 * S11: End-to-end verification of `scripts/sync-plugin.ps1` (Windows) in an
 * isolated temp directory with spaces in its path — never touching the user's
 * real plugin installation.
 */
export async function s11PluginPackagingAndSync({
  repoRoot,
  binPath,
  makeTmpDir,
}) {
  const t0 = performance.now();
  const baseTmp = fs.realpathSync.native(makeTmpDir("s11-plugin"));
  const stateDir = path.join(baseTmp, "state");
  const codexHome = path.join(stateDir, "codex-home");
  const isolatedEnv = buildIsolatedEnv(stateDir, { CODEX_HOME: codexHome, PATH: `${stateDir};${process.env.PATH}` });
  const runSync = createSyncRunner(isolatedEnv);
  const verifyScript = path.join(repoRoot, "scripts", "verify-install.mjs");
  const runVerifyInstall = (verifyArgs, session = {}) =>
    execFileSync(process.execPath, [verifyScript, ...verifyArgs], {
      cwd: repoRoot,
      env: { ...isolatedEnv, ...session },
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  // Intentionally include spaces in the target path to verify quoting & JSON escaping.
  const pluginDir = path.join(baseTmp, "agyrs plugin dir");
  const binName = "agyrs.exe";
  const targetBin = path.join(pluginDir, "bin", binName);
  const serviceName = "agyrs";
  const mcpConfigPath = path.join(pluginDir, "mcp_config.json");
  const hooksConfigPath = path.join(pluginDir, "hooks.json");

  const targetRulesPath = path.join(pluginDir, "rules", "AGENTS.md");
  const rulesManifestPath = path.join(pluginDir, ".rules-sha256");
  const codeOnlyRuleFile = "AGENTS.windows-code.md";
  const codeOnlyRuleRaw = fs.readFileSync(
    path.join(repoRoot, "plugin", "rules", codeOnlyRuleFile),
    "utf8",
  );

  let lockHolder = null;
  let sourceLockHolder = null;
  try {
    // Share a disposable release copy with the publication and recovery probes.
    const releasePkgDir = path.join(baseTmp, "release-pkg");
    fs.mkdirSync(releasePkgDir, { recursive: true });
    const pkgSiblingBin = path.join(releasePkgDir, binName);
    fs.copyFileSync(binPath, pkgSiblingBin);
    fs.copyFileSync(path.join(repoRoot, "LICENSE"), path.join(releasePkgDir, "LICENSE"));
    for (const dirName of ["codex", "plugin", "skills"]) {
      fs.cpSync(path.join(repoRoot, dirName), path.join(releasePkgDir, dirName), { recursive: true });
    }
    const releaseScripts = path.join(releasePkgDir, "scripts");
    fs.mkdirSync(releaseScripts);
    const host = findWindowsShell();
    const ps = ["-NoProfile", "-File"];
    const psOpts = { env: isolatedEnv, encoding: "utf8", stdio: "pipe" };
    const files = execFileSync(host, [...ps, path.join(repoRoot, "scripts/verify-release.ps1"), "-ListScripts"], psOpts);
    for (const file of files.trim().split(/\r?\n/)) {
      fs.copyFileSync(path.join(repoRoot, "scripts", file), path.join(releaseScripts, file));
    }
    checkSyncDestinations({ repoRoot: releasePkgDir, baseTmp, runSync, sha256File });

    await workspaceProtectionSync({ repoRoot, binPath, baseTmp });
    readPreviewSync({ repoRoot, binPath, baseTmp, runVerifyInstall });
    // 1. Dry-run (code-only via -SkipShell) must not mutate disk.
    const dryOut = runSync({
      repoRoot,
      pluginDir,
      binPath,
      skipShell: true,
      dryRun: true,
    });
    assert.ok(dryOut.includes("[DryRun]"), `Expected [DryRun] output, got:\n${dryOut}`);
    assert.match(dryOut, /Rule action: create/);
    assert.match(dryOut, /add mcpServers\.agyrs\.args .*--profile.*code/);
    assert.match(dryOut, /add mcpServers\.agyrs\.env\.AGYRS_MAX_INLINE_BYTES \(redacted\)/);
    assert.ok(
      dryOut.includes(".install-manifest.json"),
      `Expected [DryRun] install manifest hint, got:\n${dryOut}`,
    );
    assert.equal(fs.existsSync(pluginDir), false, "DryRun must not create target pluginDir");

    // 2. First code-only install into spaced path: renders valid UTF-8 (no BOM) JSON & syncs assets/rules/skills.
    runSync({ repoRoot, pluginDir, binPath, skipShell: true }, {
      AGYRS_HOST_PROFILE: "codex", AGYRS_OUTPUT_PROFILE: "adaptive",
      AGYRS_READ_EXPAND: "invalid-parent", AGYRS_OUTPUT_DEDUP: "invalid-parent", AGYRS_MAX_INLINE_BYTES: "4096",
    });

    // Corrupt persisted MCP configuration must fail before any binary or config replacement.
    const badConfigPath = path.join(pluginDir, "mcp_config.json");
    const stableBinaryHash = sha256File(targetBin);
    const originalConfig = fs.readFileSync(badConfigPath);
    try {
      for (const [contents, expected] of [
        ["null\n", /Invalid JSON|Invalid .*mcp_config/i],
        ['{"mcpServers":[]}\n', /Invalid .*mcp_config.*mcpServers|mcpServers/i],
      ]) {
        const invalidConfig = Buffer.from(contents);
        fs.writeFileSync(badConfigPath, invalidConfig);
        assert.throws(() => runSync({ repoRoot, pluginDir, binPath, skipShell: true, dryRun: true }), error =>
          error.status === 1 && expected.test(error.stderr));
        assert.deepEqual(fs.readFileSync(badConfigPath), invalidConfig, "Invalid config preflight must preserve config bytes");
        assert.equal(sha256File(targetBin), stableBinaryHash, "Invalid config preflight must preserve installed binary");
      }
    } finally {
      fs.writeFileSync(badConfigPath, originalConfig);
    }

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
    const codeManifestBytes = fs.readFileSync(installManifestPath);
    try {
      for (const [change, field] of [
        [{ managed_files: { ...codeInstallManifest.managed_files, "rules/AGENTS.md": true } }, "rules/AGENTS.md"],
        [{ rules_skipped: "yes" }, "rules_skipped"],
      ]) {
        fs.writeFileSync(installManifestPath, JSON.stringify({ ...codeInstallManifest, ...change }));
        assert.throws(() => runVerifyInstall(["--plugin-dir", pluginDir, "--json"]),
          err => err.status === 1 && JSON.parse(err.stdout).errors.some(issue => issue.includes(field)));
      }
    } finally {
      fs.writeFileSync(installManifestPath, codeManifestBytes);
    }

    const codeVerifyRaw = runVerifyInstall([
      "--plugin-dir",
      pluginDir,
      "--mode",
      "code-only",
      "--check-source",
      "--json",
    ]);
    const codeVerify = JSON.parse(codeVerifyRaw);
    assert.equal(codeVerify.ok, true, `Code-only install verify failed: ${codeVerifyRaw}`);
    assert.equal(codeVerify.checks.installation_consistency, "passed");
    assert.match(codeVerify.checks.plugin_enabled, /^unverified/);
    assert.match(codeVerify.checks.hook_trust_drift, /^not applicable/);
    assert.match(codeVerify.checks.hook_trigger, /^unverified/);
    assert.match(codeVerify.checks.transaction_ownership, /^unverified/);
    assert.equal(codeVerify.errors.length, 0);

    // A stale Cargo build must not override an explicit candidate, even from a different cwd.
    const cargoTarget = path.join(baseTmp, "cargo target");
    const otherBin = path.join(cargoTarget, "release", binName);
    fs.mkdirSync(path.dirname(otherBin), { recursive: true });
    fs.writeFileSync(otherBin, "hash this file without executing it");
    const targetEnv = { CARGO_TARGET_DIR: path.relative(repoRoot, cargoTarget), CARGO_BUILD_TARGET: "" };
    const verifyOpts = { repoRoot, cwd: stateDir, pluginDir, verify: true };
    const buildMismatch = /Binary SHA-256 mismatch against .*cargo target/;
    assert.match(runSync(verifyOpts, targetEnv), buildMismatch);
    assert.doesNotMatch(runSync({ ...verifyOpts, binPath }, targetEnv), buildMismatch);
    const x64Target = "x86_64-pc-windows-msvc";
    const explicitRelease = path.join(cargoTarget, x64Target, "release");
    fs.mkdirSync(explicitRelease, { recursive: true });
    fs.copyFileSync(otherBin, path.join(explicitRelease, binName));
    assert.match(
      runSync(verifyOpts, { ...targetEnv, CARGO_BUILD_TARGET: x64Target }),
      /Binary SHA-256 mismatch against .*x86_64-pc-windows-msvc/,
    );
    assert.throws(
      () => runSync({ ...verifyOpts, binPath: otherBin }),
      error => error.status === 1 && buildMismatch.test(error.stderr),
    );
    assert.throws(
      () => runVerifyInstall(["--plugin-dir", pluginDir, "--strict-source", "--json"], targetEnv),
      error => error.status === 1 && JSON.parse(error.stdout).errors.some(issue => buildMismatch.test(issue)),
    );

    assert.ok(fs.existsSync(targetBin), `Missing installed binary: ${targetBin}`);
    assert.ok(fs.existsSync(path.join(pluginDir, "plugin.json")), "Missing plugin.json");
    assert.ok(fs.existsSync(path.join(pluginDir, "LICENSE")), "Missing LICENSE");
    assert.ok(fs.existsSync(path.join(pluginDir, "assets", "logo.svg")), "Missing assets/logo.svg");
    assert.ok(fs.existsSync(targetRulesPath), "Missing rules/AGENTS.md");
    assert.equal(
      readManagedRule(pluginDir),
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
      fs.existsSync(path.join(pluginDir, "skills", "agyrs-code-intel", "SKILL.md")),
      "Missing synced agyrs-code-intel skill",
    );
    assert.ok(
      fs.existsSync(path.join(pluginDir, "skills", "agyrs-edit-shell", "SKILL.md")),
      "Missing synced agyrs-edit-shell skill (synced in both unified and -SkipShell modes)",
    );
    const codeSkill = fs.readFileSync(path.join(pluginDir, "skills", "agyrs-code-intel", "SKILL.md"), "utf8");
    assert.match(codeSkill, /## Read-only CLI fallbacks/);
    assert.doesNotMatch(codeSkill, /In Codex|agyrs-codex/);
    const editSkill = fs.readFileSync(path.join(pluginDir, "skills", "agyrs-edit-shell", "SKILL.md"), "utf8");
    assert.match(editSkill, /Always pass absolute `cwd`/);
    assert.match(editSkill, /apply_edits/);
    assert.match(editSkill, /rename_symbol/);
    assert.match(editSkill, /\[effects: applied\]/);
    assert.doesNotMatch(editSkill, /\bexec\b|exec_batch|log_read|job_|verify|format: true/i);
    assert.doesNotMatch(editSkill, /Codex|apply_patch|and `tests`|tests: "zero"/);
    for (const retiredSkill of ["agyrs-recon", "agyrs-atomic-refactor", "agyrs-cli", "agyrs-shell"]) {
      assert.equal(
        fs.existsSync(path.join(pluginDir, "skills", retiredSkill)),
        false,
        `Retired skill ${retiredSkill} must not be synced`,
      );
    }

    const { raw: mcpRaw, parsed: mcpJson } = readJsonNoBom(mcpConfigPath);
    assert.ok(!mcpRaw.includes("__AGYRS_BIN__"), "Unrendered __AGYRS_BIN__ placeholder");
    assert.equal(mcpJson.mcpServers[serviceName].command, targetBin);
    assert.equal(mcpJson.mcpServers.shell, undefined);
    assert.deepEqual(mcpJson.mcpServers[serviceName].tools, {
      batch_search: { eager: true }, apply_edits: { eager: true }, quick_outline: { eager: true }, read_slices: { eager: true },
    });
    // Previous code-only and unified installs omitted quick_outline from the eager set.
    const checkEagerUpgrade = (dir, config, current) => {
      const previous = structuredClone(current);
      delete previous.mcpServers.agyrs.tools.quick_outline;
      const pinned = structuredClone(previous);
      const server = pinned.mcpServers.agyrs;
      server.args.push("--eager-tools", Object.keys(server.tools).join(","));
      fs.writeFileSync(config, JSON.stringify(pinned));
      runSync({ repoRoot, pluginDir: dir, binPath });
      assert.deepEqual(readJsonNoBom(config).parsed, pinned);
      fs.writeFileSync(config, JSON.stringify(previous));
      runSync({ repoRoot, pluginDir: dir, binPath });
      assert.deepEqual(readJsonNoBom(config).parsed, current);
    };
    checkEagerUpgrade(pluginDir, mcpConfigPath, mcpJson);
    const codeOnlyEnv = mcpJson.mcpServers[serviceName].env || {};
    assert.equal(codeOnlyEnv.AGYRS_MAX_INLINE_BYTES, "10200");
    assert.deepEqual(
      Object.keys(codeOnlyEnv).filter((k) => k.startsWith("AGYRS_SHELL_")),
      [],
      `Windows -SkipShell mcp_config.json must not contain AGYRS_SHELL_* env vars: ${JSON.stringify(codeOnlyEnv)}`,
    );

    runSync({ repoRoot, pluginDir, binPath, toolLoading: "lazy" });
    const lazy = readJsonNoBom(mcpConfigPath).parsed.mcpServers.agyrs;
    assert.equal(lazy.tools, undefined);
    assert.deepEqual(lazy.args.slice(-2), ["--eager-tools", "none"]);
    assert.deepEqual(lazy.env, codeOnlyEnv);
    runSync({ repoRoot, pluginDir, binPath });
    assert.deepEqual(readJsonNoBom(mcpConfigPath).parsed.mcpServers.agyrs, lazy);
    const codexDir = path.join(baseTmp, "codex market");
    fs.writeFileSync(path.join(stateDir, "codex.cmd"), '@echo off\r\nnode "%~dp0codex.cjs" %*\r\n');
    fs.writeFileSync(path.join(stateDir, "codex.cjs"), `
      const fs = require('node:fs');
      const path = require('node:path');
      const home = process.env.CODEX_HOME;
      const marketFile = path.join(home, 'market.json');
      const root = fs.existsSync(marketFile) && JSON.parse(fs.readFileSync(marketFile));
      const args = process.argv.slice(2);
      const source = root && path.join(root, 'plugins', 'agyrs');
      const manifest = dir => JSON.parse(fs.readFileSync(path.join(dir, '.codex-plugin', 'plugin.json')));
      if (args[1] === 'marketplace' && args[2] === 'list') {
        console.log(JSON.stringify({ marketplaces: root ? [{ name: 'agyrs-local', root }] : [] }));
      } else if (args[1] === 'marketplace' && args[2] === 'add') {
        fs.mkdirSync(home, { recursive: true });
        fs.writeFileSync(marketFile, JSON.stringify(args[3]));
      } else if (args[1] === 'add') {
        const assert = require('node:assert/strict');
        assert.ok(fs.existsSync(path.join(root, '.agyrs-sync.lock')), 'Marketplace unlocked during plugin add');
        const bin = fs.readdirSync(path.join(source, 'bin'));
        assert.deepEqual(bin.filter(name => /^agyrs[.]exe[.](old|new)[.]/i.test(name)), [], 'Transient image in package');
        if (process.env.S11_FAIL_CODEX_ADD === '1') {
          console.error('S11 injected plugin add failure');
          process.exit(17);
        }
        const version = manifest(source).version;
        fs.cpSync(source, path.join(home, 'plugins/cache/agyrs-local/agyrs', version), { recursive: true });
        fs.writeFileSync(path.join(home, 'version'), version);
      } else if (args[1] === 'list') {
        const version = fs.readFileSync(path.join(home, 'version'), 'utf8');
        console.log(JSON.stringify({ installed: [{ name: 'agyrs', enabled: true, version, source: { path: source } }] }));
      } else process.exit(1);
    `);
    const defaults = { repoRoot, pluginDir, binPath, codexDir, hostTarget: null };
    for (const hostTarget of ["Codex", "All", "Antigravity"]) {
      assert.throws(() => runSync({
        ...defaults, hostTarget, codexDir: hostTarget === "Antigravity" ? "" : codexDir,
        dryRun: true, binPath: path.join(baseTmp, "missing engine.exe"),
      }), error => error.status === 1 && /Expected agyrs binary not found/.test(error.stderr));
    }
    const rejectSetting = (options, key) => assert.throws(
      () => runSync({ ...defaults, ...options }, { [key]: "maybe" }),
      error => error.status === 1 && error.stderr.includes(key),
    );
    rejectSetting({ hostTarget: "Codex", dryRun: true }, "AGYRS_OUTPUT_DEDUP");
    const preflightDir = path.join(baseTmp, "preflight plugin");
    rejectSetting({ pluginDir: preflightDir }, "AGYRS_READ_EXPAND");
    assert.equal(fs.existsSync(preflightDir), false, "Codex preflight must precede Antigravity writes");
    assert.match(runSync({ ...defaults, dryRun: true }), /Would install and verify the Codex plugin/);
    assert.equal(fs.existsSync(codexDir), false);
    assert.equal(fs.existsSync(codexHome), false);

    const defaultMarket = path.join(stateDir, "agyrs", "codex-marketplace");
    const marketOpts = { repoRoot: releasePkgDir, pluginDir, hostTarget: "Codex", marketOnly: true };
    const preview = runSync({ ...marketOpts, dryRun: true });
    assert.ok(preview.includes(path.join(defaultMarket, "plugins", "agyrs")), preview);
    assert.equal(fs.existsSync(defaultMarket), false);
    assert.throws(() => runSync({ ...marketOpts, dryRun: true }, { LOCALAPPDATA: "relative" }), /LOCALAPPDATA/);
    runSync(marketOpts);
    assert.ok(fs.existsSync(path.join(defaultMarket, ".agents", "plugins", "marketplace.json")));
    assert.match(runSync({ ...marketOpts, verify: true }), /marketplace only/);
    const synced = runSync({ ...defaults, toolLoading: "eager" });
    assert.match(synced, /Codex installation consistency: passed/);
    assert.match(synced, /Codex plugin enabled: true/);
    assert.match(synced, /Codex hook trust drift: unknown/);
    assert.match(synced, /Codex hook trigger: unverified/);
    assert.match(synced, /Codex transaction ownership: unverified/);
    assert.doesNotMatch(synced, /Plugin sync completed cleanly/);
    assert.match(synced, /agyrs install verify PASSED/);
    rejectSetting({ hostTarget: "Codex", verify: true }, "AGYRS_OUTPUT_DEDUP");
    const repeatSync = runSync({ ...defaults, hostTarget: "Codex" }, {
      AGYRS_OUTPUT_PROFILE: "invalid-parent", AGYRS_OUTPUT_DEDUP: "0", AGYRS_READ_EXPAND: "0", AGYRS_MAX_INLINE_BYTES: "4096",
    });
    assert.match(repeatSync, /Skipping reinstall/);
    const mismatch = path.join(baseTmp, "different engine");
    fs.mkdirSync(path.join(mismatch, "bin"), { recursive: true });
    fs.writeFileSync(path.join(mismatch, "bin", binName), "old engine");
    assert.throws(() => runSync({ ...defaults, pluginDir: mismatch, verify: true }), /different engine binaries/);
    const installedVersion = fs.readFileSync(path.join(codexHome, "version"), "utf8");
    const cache = path.join(codexHome, "plugins/cache/agyrs-local/agyrs", installedVersion);
    assert.equal(sha256File(path.join(cache, "bin", binName)), sha256File(targetBin));
    const trustConfig = path.join(codexHome, "config.toml");
    const events = ["session_start", "user_prompt_submit", "pre_tool_use", "post_tool_use"];
    fs.writeFileSync(trustConfig, events.map((event, index) => [
      `[hooks.state."agyrs@agyrs-local:hooks/hooks.json:${event}:0:0"]`,
      `trusted_hash = "sha256:${String(index).repeat(64)}"`,
      `trusted_content_hash = "sha256:${"a".repeat(64)}"`,
    ].join("\n")).join("\n"));
    const thread = "s11-codex-thread";
    const shortHash = value => crypto.createHash("sha256").update(value).digest("hex").slice(0, 16);
    const journalFor = root => {
      const rootKey = shortHash(fs.realpathSync.native(root).replaceAll("\\", "/").replace(/[A-Z]/g, c => c.toLowerCase()));
      return path.join(isolatedEnv.AGYRS_PLUGIN_DATA, "checkpoints", rootKey, shortHash(thread));
    };
    const journal = journalFor(baseTmp);
    fs.mkdirSync(journal, { recursive: true });
    const record = { root: baseTmp, time_ms: Date.now(), changes: [{}] };
    fs.writeFileSync(path.join(journal, "t001.json"), JSON.stringify({ ...record, id: 1, source: "hook", hook_batch: "a".repeat(64) }));
    fs.writeFileSync(path.join(journal, "t002.json"), JSON.stringify({ ...record, id: 2, source: "apply" }));
    const meta = { version: 1, floor: 0, latest: 2, updated_at_ms: record.time_ms };
    const metaPath = path.join(journal, "meta.json");
    fs.writeFileSync(metaPath, JSON.stringify(meta));
    const verifyReceipt = (cwd = baseTmp) => runSync({
      ...defaults, hostTarget: "Codex", cwd, verify: true,
    }, { CODEX_THREAD_ID: thread, AGYRS_SESSION_ID: "parent-thread" });
    const receipt = verifyReceipt();
    assert.match(receipt, /Codex hook trust drift: unknown .*4 saved records/);
    assert.doesNotMatch(receipt, /Codex reload:|Codex active sessions:/);
    assert.match(receipt, /Codex hook trigger: observed .*t001.*version unverified/);
    assert.match(receipt, /Codex transaction ownership: matched .*t001/);
    const subdir = path.join(baseTmp, "sub project", "src");
    fs.mkdirSync(subdir, { recursive: true });
    fs.mkdirSync(path.join(baseTmp, ".git"));
    assert.match(verifyReceipt(subdir), /Codex transaction ownership: matched .*t001/);
    // An ordinary edit has its own journal, while the patch belongs to the enclosing repo.
    const childJournal = journalFor(subdir);
    fs.mkdirSync(childJournal, { recursive: true });
    fs.writeFileSync(path.join(childJournal, "t001.json"), JSON.stringify({ ...record, root: subdir, id: 1, source: "apply" }));
    fs.writeFileSync(path.join(childJournal, "meta.json"), JSON.stringify({ ...meta, latest: 1 }));
    assert.match(verifyReceipt(subdir), /Codex transaction ownership: matched .*t001/);
    const project = path.dirname(subdir);
    fs.writeFileSync(path.join(project, ".git"), "gitdir: ../.git/worktrees/sub\n");
    assert.match(verifyReceipt(subdir), /Codex transaction ownership: unverified/);

    // Follow the junction into the linked worktree before looking up its Git root.
    const junction = path.join(baseTmp, "source junction");
    fs.mkdirSync(path.join(subdir, "lib"));
    fs.symlinkSync(subdir, junction, "junction");
    const nestedJournal = journalFor(project);
    fs.mkdirSync(nestedJournal, { recursive: true });
    fs.writeFileSync(path.join(nestedJournal, "t002.json"), JSON.stringify({
      ...record, root: path.toNamespacedPath(project), id: 2, source: "hook", hook_batch: "b".repeat(64),
    }));
    fs.writeFileSync(path.join(nestedJournal, "meta.json"), JSON.stringify({ ...meta, floor: 1 }));
    const linkedReceipt = verifyReceipt(path.join(junction, "lib"));
    assert.match(linkedReceipt, /Codex hook trigger: observed .*t002/);
    assert.match(linkedReceipt, /Codex transaction ownership: matched .*t002/);
    fs.writeFileSync(metaPath, JSON.stringify({ ...meta, discarded: [1] }));
    fs.utimesSync(trustConfig, 1, 1);
    const discarded = verifyReceipt();
    assert.match(discarded, /Codex hook trust drift: possible/);
    assert.match(discarded, /Codex hook trigger: unverified/);
    assert.match(discarded, /Codex transaction ownership: unverified/);
    fs.writeFileSync(path.join(cache, ".mcp.json"), "{}");
    assert.throws(() => runSync({ ...defaults, verify: true }), /Codex plugin cache file/);
    assert.match(runSync({ ...defaults, hostTarget: "Codex", marketOnly: true, verify: true }), /Codex marketplace/);
    const codexOnly = runSync({ ...defaults, hostTarget: "Codex" });
    assert.match(codexOnly, /Codex installation consistency: passed/);
    assert.doesNotMatch(codexOnly, /agyrs install verify PASSED/);
    assert.match(runSync({ ...defaults, verify: true }), /agyrs install verify PASSED/);
    const codexPackage = path.join(codexDir, "plugins", "agyrs");
    assert.equal(sha256File(path.join(codexPackage, "bin", binName)), sha256File(targetBin));
    const codexServer = readJsonNoBom(path.join(codexPackage, ".mcp.json")).parsed.mcpServers.agyrs;
    assert.equal(codexServer.command, "./bin/agyrs.exe");
    assert.equal(codexServer.cwd, ".");
    assert.equal(codexServer.startup_timeout_sec, 30);
    assert.equal(codexServer.tool_timeout_sec, 180);
    const codexTools = codexServer.args.at(-1);
    assert.deepEqual(codexServer.args, ["mcp", "--ipc", "--tools", codexTools]);
    assert.equal(new Set(codexTools.split(",")).size, 19);
    assert.ok(codexTools.split(",").includes("job_wait"));
    assert.equal(fs.existsSync(path.join(codexPackage, "hooks", "codex_hook.py")), false);
    assert.equal(fs.existsSync(path.join(codexPackage, "bin", "start-mcp.cmd")), false);
    const codexSkills = JSON.parse(execFileSync(binPath, ["--tools", codexTools, "schema", "--skills"], {
      env: { ...isolatedEnv, ...codexServer.env }, encoding: "utf8",
    })).skills;
    for (const skill of ["agyrs-code-intel", "agyrs-edit-shell"]) {
      const relative = path.join("skills", skill, "SKILL.md");
      assert.equal(fs.readFileSync(path.join(codexPackage, relative), "utf8"), codexSkills[skill].text);
    }
    const codexEditSkill = fs.readFileSync(path.join(codexPackage, "skills", "agyrs-edit-shell", "SKILL.md"), "utf8");
    assert.match(codexEditSkill, /`exec_command`/);
    assert.match(codexEditSkill, /`apply_patch`/);
    assert.doesNotMatch(codexEditSkill, /Antigravity|`run_command`|`manage_task`|`edit_file`|`write_file`|-ScrubEnv|-ShellTools/);
    assert.equal(codexServer.env.AGYRS_HOST_PROFILE, "codex");
    assert.equal(codexServer.env.AGYRS_OUTPUT_PROFILE, "adaptive");
    for (const key of ["AGYRS_MAX_INLINE_BYTES", "AGYRS_OUTPUT_DEDUP", "AGYRS_READ_EXPAND",
      "CODEX_HOME", "AGYRS_WORKSPACE_BROKER", "AGYRS_LSP_DISABLE"]) {
      assert.ok(codexServer.env_vars.includes(key), key);
    }
    assert.equal(codexServer.env_vars.includes("AGYRS_HOT_RELOAD"), false);
    for (const retired of ["AGYRS_INDEX_USN", "AGYRS_NATIVE_SCAN"]) {
      assert.ok(!codexServer.env_vars.includes(retired), retired);
    }
    assert.equal(codexServer.env.AGYRS_SHELL_SCRUB_ENV, "1");
    assert.equal("AGYRS_SHELL_REDACT_OUTPUT" in codexServer.env, false);
    const codexHooks = readJsonNoBom(path.join(codexPackage, "hooks", "hooks.json")).parsed.hooks;
    assert.equal(codexHooks.PreToolUse[0].matcher, "^apply_patch$");
    assert.equal(codexHooks.PostToolUse[0].matcher, "^apply_patch$");
    assert.equal("AGYRS_LSP_CPP_BIN" in codexServer.env, false);
    const codexHooksPath = path.join(codexPackage, "hooks", "hooks.json");
    const command = codexHooks.PreToolUse[0].hooks[0].command;
    const managed = fs.readFileSync(codexHooksPath, "utf8");
    const oldLauncher = `powershell.exe -NoProfile -NonInteractive -Command "[Console]::OutputEncoding=[Text.UTF8Encoding]::new([bool]0); & ([IO.Path]::Combine([Environment]::GetEnvironmentVariable('PLUGIN_ROOT'),'bin','start-mcp.cmd')) hook-codex`;
    const unphasedCommand = `${oldLauncher}"`;
    let unphased = managed;
    let phased = managed;
    for (const event of ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse"]) {
      const current = codexHooks[event][0].hooks[0].command;
      assert.equal(current, `& "$env:PLUGIN_ROOT\\bin\\agyrs.exe" hook-codex ${event}`);
      unphased = unphased.replace(JSON.stringify(current), JSON.stringify(unphasedCommand));
      phased = phased.replace(JSON.stringify(current), JSON.stringify(`${oldLauncher} ${event}"`));
    }
    const legacyCommand = `python -I -X utf8 -c "import os, runpy; runpy.run_path(os.path.join(os.environ['PLUGIN_ROOT'], 'hooks', 'codex_hook.py'), run_name='__main__')"`;
    const legacy = unphased.replaceAll(JSON.stringify(unphasedCommand), JSON.stringify(legacyCommand));
    for (const previous of [legacy, unphased, phased.replace(/\r?\n/g, "\n"), phased.replace(/\r?\n/g, "\r\n")]) {
      fs.writeFileSync(codexHooksPath, previous);
      runSync({ repoRoot, pluginDir, binPath, codexDir, hostTarget: "Codex" });
      assert.equal(fs.readFileSync(codexHooksPath, "utf8"), managed);
    }
    for (const event of ["PreToolUse", "PostToolUse"]) {
      const truncated = execFileSync("pwsh", ["-NoProfile", "-Command", codexHooks[event][0].hooks[0].command], {
        cwd: repoRoot,
        env: { ...isolatedEnv, PLUGIN_ROOT: codexPackage },
        input: '{"hook_event_name":',
        encoding: "utf8",
      });
      const output = JSON.parse(truncated).hookSpecificOutput;
      assert.equal(output.hookEventName, event);
      assert.equal(output.permissionDecision, event === "PreToolUse" ? "deny" : undefined);
    }
    const nativeHook = execFileSync("pwsh", ["-NoProfile", "-Command", command], {
      cwd: repoRoot,
      env: { ...isolatedEnv, PLUGIN_ROOT: codexPackage },
      input: JSON.stringify({
        hook_event_name: "PreToolUse", tool_name: "apply_patch", cwd: repoRoot,
        tool_input: { command: "*** Begin Patch\n*** Add File: .git/中文.txt\n+deny\n*** End Patch\n" },
      }),
      encoding: "utf8",
    });
    const decision = JSON.parse(nativeHook).hookSpecificOutput;
    assert.equal(decision.permissionDecision, "deny");
    assert.match(decision.permissionDecisionReason, /中文\.txt/);
    const customizedCodexHooks = readJsonNoBom(codexHooksPath).parsed;
    customizedCodexHooks.customSetting = true;
    fs.writeFileSync(codexHooksPath, JSON.stringify(customizedCodexHooks), "utf8");
    assert.equal(readJsonNoBom(codexHooksPath).parsed.customSetting, true);
    const cachedHooksPath = path.join(cache, "hooks", "hooks.json");
    const codexOptions = { ...defaults, hostTarget: "Codex" };
    const cachedOriginal = fs.readFileSync(cachedHooksPath);
    try {
      for (const verify of [true, false]) {
        const different = runSync({ ...codexOptions, verify });
        assert.match(different, /custom hooks differ from the installed cache/i);
        assert.doesNotMatch(different, /source and cache match|Codex cache matches/);
        assert.deepEqual(fs.readFileSync(cachedHooksPath), cachedOriginal);
        assert.deepEqual(readJsonNoBom(codexHooksPath).parsed, customizedCodexHooks);
      }
      fs.unlinkSync(cachedHooksPath);
      const missing = runSync({ ...codexOptions, verify: true });
      assert.match(missing, /custom hooks missing from the installed cache/i);
      assert.doesNotMatch(missing, /source and cache match/);
      assert.equal(fs.existsSync(cachedHooksPath), false);
      fs.copyFileSync(codexHooksPath, cachedHooksPath);
      assert.match(runSync({ ...codexOptions, verify: true }), /source and cache match/);
    } finally {
      fs.writeFileSync(cachedHooksPath, cachedOriginal);
    }
    runSync({ repoRoot, pluginDir, binPath, codexDir, hostTarget: "Codex", forceTemplates: true });
    assert.equal(readJsonNoBom(codexHooksPath).parsed.customSetting, undefined);
    const hookResult = execFileSync("pwsh", ["-NoProfile", "-Command", command], {
      cwd: repoRoot,
      env: { ...isolatedEnv, PLUGIN_ROOT: codexPackage },
      input: JSON.stringify({ hook_event_name: "PreToolUse", tool_name: "apply_patch", tool_input: null, cwd: repoRoot }),
      encoding: "utf8",
      stdio: ["pipe", "pipe", "pipe"],
    });
    const missingBody = JSON.parse(hookResult).hookSpecificOutput;
    assert.equal(missingBody.permissionDecision, "deny");
    assert.match(missingBody.permissionDecisionReason, /tool_input\.command/);
    runSync({ repoRoot, pluginDir, binPath, codexDir, hostTarget: "Codex", verify: true });
    fs.writeFileSync(path.join(codexPackage, "bin", binName), "stale binary");
    assert.throws(() => runSync({ repoRoot, pluginDir, binPath, codexDir, hostTarget: "Codex", verify: true }));
    runSync({ repoRoot, pluginDir, binPath, codexDir, hostTarget: "Codex" });
    const codexDryRun = runSync({ repoRoot, pluginDir, binPath, codexDir, hostTarget: "Codex", dryRun: true });
    assert.match(codexDryRun, /\[DryRun\] Would sync/);
    const eager = readJsonNoBom(mcpConfigPath).parsed.mcpServers.agyrs;
    assert.deepEqual(eager.tools, mcpJson.mcpServers.agyrs.tools);
    assert.equal(eager.args.includes("none"), false);
    const mixedConfig = readJsonNoBom(mcpConfigPath).parsed;
    mixedConfig.mcpServers.agyrs.tools.checkpoint = { eager: true, custom: "keep" };
    fs.writeFileSync(mcpConfigPath, JSON.stringify(mixedConfig), "utf8");
    runSync({ repoRoot, pluginDir, binPath, toolLoading: "eager" });
    assert.deepEqual(readJsonNoBom(mcpConfigPath).parsed.mcpServers.agyrs.tools.checkpoint, { custom: "keep" });
    const { raw: hooksRaw, parsed: hooksJson } = readJsonNoBom(hooksConfigPath);
    assert.ok(!hooksRaw.includes("__AGYRS_BIN_CMD__"), "Unrendered __AGYRS_BIN_CMD__ placeholder");
    assert.equal(
      hooksJson["agyrs-snapshot"].SessionStart[0].command,
      `"${targetBin}" session-start`,
      "Spaced binary path must be quoted inside hooks.json command",
    );
    assert.equal(
      hooksJson["agyrs-guard"].PreToolUse[0].matcher,
      "edit_file|write_file",
    );
    assert.equal(
      hooksJson["agyrs-guard"].PreToolUse[0].hooks[0].command,
      `"${targetBin}" hook-pre-tool`,
    );
    assert.equal(
      hooksJson["agyrs-invalidate"].PostToolUse[0].matcher,
      "edit_file|write_file",
    );
    assert.equal(
      hooksJson["agyrs-invalidate"].PostToolUse[0].hooks[0].command,
      `"${targetBin}" hook-post-tool`,
    );
    assert.equal(
      hooksJson["agyrs-notice"].PreInvocation[0].command,
      `"${targetBin}" hook-pre-invocation`,
    );

    // 3. Upgrade preserves custom user configs & customized rules, removes stale skills/rules,
    //    and on Windows hot-swaps the binary even while an old MCP process locks it.
    const customMcp = JSON.stringify({ ...mcpJson, customUserConfig: true, marker: "keep-mcp" }, null, 2);
    const customHooks = JSON.stringify({ customUserHooks: true, marker: "keep-hooks" }, null, 2);
    const customRule = "# Custom User Rules\nKeep my local tool routing preferences.\n";
    const originalRuleBaseline = fs.readFileSync(rulesManifestPath);
    fs.writeFileSync(mcpConfigPath, customMcp, "utf8");
    fs.writeFileSync(hooksConfigPath, customHooks, "utf8");
    fs.writeFileSync(targetRulesPath, customRule, "utf8");

    const staleSkillDir = path.join(pluginDir, "skills", "stale-obsolete-skill");
    const staleRulePath = path.join(pluginDir, "rules", "STALE_RULE.md");
    fs.mkdirSync(staleSkillDir, { recursive: true });
    fs.writeFileSync(path.join(staleSkillDir, "SKILL.md"), "# stale\n", "utf8");
    fs.writeFileSync(staleRulePath, "# stale\n", "utf8");

    const customPreview = runSync({ repoRoot, pluginDir, binPath, skipShell: true, dryRun: true });
    assert.match(customPreview, /Rule action: preserve customized rule/);
    assert.ok(customPreview.includes(`Would remove stale rule entry: ${staleRulePath}`));
    assert.ok(fs.existsSync(staleRulePath));
    assert.match(customPreview, /mcpServers\.agyrs unchanged/);
    const forcedPreview = runSync({ repoRoot, pluginDir, binPath, forceRules: true, dryRun: true });
    assert.match(forcedPreview, /Rule action: overwrite customized rule/);
    assert.equal(fs.readFileSync(targetRulesPath, "utf8"), customRule);

    fs.appendFileSync(targetBin, "S11 locked image");
    const lockedHash = sha256File(targetBin);
    lockHolder = await spawnLockedMcpProcess(targetBin, ["mcp"], isolatedEnv);
    const lockedHotSwapTested = true;

    const upgradeOut = runSync({ repoRoot, pluginDir, binPath, skipShell: true });
    assert.deepEqual(fs.readFileSync(rulesManifestPath), originalRuleBaseline);

    const { parsed: customRuleManifest } = readJsonNoBom(installManifestPath);
    assert.equal(
      customRuleManifest.rules_customized,
      true,
      "Manifest must record rules_customized=true when preserving user-edited AGENTS.md",
    );
    const customVerifyRaw = runVerifyInstall([
      "--plugin-dir",
      pluginDir,
      "--mode",
      "code-only",
      "--check-source",
      "--json",
    ]);
    const customVerify = JSON.parse(customVerifyRaw);
    assert.ok(customVerify.warnings.some((warning) => warning.includes("agyrs-guard.PreToolUse")));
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
    runSync({ repoRoot, pluginDir, binPath, skipShell: true, skipRules: true });
    assert.deepEqual(fs.readFileSync(rulesManifestPath), originalRuleBaseline);
    const { parsed: skipRulesManifest } = readJsonNoBom(installManifestPath);
    assert.equal(
      skipRulesManifest.rules_customized,
      true,
      "-SkipRules / --skip-rules must preserve rules_customized=true for existing customized rules",
    );
    const skipRulesVerifyRaw = runVerifyInstall([
      "--plugin-dir",
      pluginDir,
      "--mode",
      "code-only",
      "--check-source",
      "--json",
    ]);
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
      assert.ok(binEntries.some(name => name.startsWith("agyrs.exe.old.") &&
        sha256File(path.join(pluginDir, "bin", name)) === lockedHash));
      assert.equal(sha256File(targetBin), sha256File(binPath));
      const replacement = await spawnLockedMcpProcess(targetBin, ["mcp"], isolatedEnv);
      try {
        await Promise.all([lockHolder, replacement].map(assertMcpStillServing));
      } finally {
        await stopChild(replacement);
      }
      await stopChild(lockHolder);
      lockHolder = null;
    }

    // 4. Force-templates + force-rules overwrites custom configs/rules and cleans up prior Windows `.old.*` backups.
    const protectedConfig = JSON.parse(customMcp);
    const beforeForce = protectedConfig.mcpServers[serviceName];
    beforeForce.env.AGYRS_READ_ONLY_DIRS = baseTmp;
    beforeForce.args.push("--read-only-dir", baseTmp, `--read-only-dir=${pluginDir}`);
    fs.writeFileSync(mcpConfigPath, JSON.stringify(protectedConfig));
    runSync({
      repoRoot,
      pluginDir,
      binPath,
      skipShell: true,
      forceTemplates: true,
      forceRules: true,
    });

    const { parsed: reRenderedMcp } = readJsonNoBom(mcpConfigPath);
    assert.equal(reRenderedMcp.mcpServers[serviceName].command, targetBin);
    assert.equal(reRenderedMcp.mcpServers[serviceName].env.AGYRS_READ_ONLY_DIRS, baseTmp);
    assert.deepEqual(reRenderedMcp.mcpServers[serviceName].args.slice(-4),
      ["--read-only-dir", baseTmp, "--read-only-dir", pluginDir]);
    const { raw: reRenderedHooksRaw, parsed: reRenderedHooks } = readJsonNoBom(hooksConfigPath);
    assert.ok(!reRenderedHooksRaw.includes("__AGYRS_BIN_CMD__"));
    assert.equal(
      reRenderedHooks["agyrs-snapshot"].SessionStart[0].command,
      `"${targetBin}" session-start`,
    );
    assert.equal(
      reRenderedHooks["agyrs-guard"].PreToolUse[0].hooks[0].command,
      `"${targetBin}" hook-pre-tool`,
    );
    assert.equal(
      reRenderedHooks["agyrs-invalidate"].PostToolUse[0].hooks[0].command,
      `"${targetBin}" hook-post-tool`,
    );
    assert.equal(
      reRenderedHooks["agyrs-notice"].PreInvocation[0].command,
      `"${targetBin}" hook-pre-invocation`,
    );
    assert.equal(
      readManagedRule(pluginDir),
      codeOnlyRuleRaw,
      "force-rules must restore rules/AGENTS.md to the repository default",
    );

    const binEntriesAfter = fs.readdirSync(path.join(pluginDir, "bin"));
    assert.equal(
      binEntriesAfter.some((name) => name.startsWith("agyrs.exe.old.")),
      false,
      `Stale .old.* binaries should be cleaned on subsequent sync, saw: ${binEntriesAfter.join(", ")}`,
    );

    // 5. Simulated prebuilt release archive (no Cargo.toml):
    //    auto-detects the sibling binary, resolves relative paths
    //    (including spaces & [brackets]), and auto-upgrades unmodified default rules.
    const { target } = JSON.parse(execFileSync(pkgSiblingBin, ["--build-info"], psOpts));
    assert.equal(target, x64Target);
    const verifyPackage = (...args) => execFileSync(host, [
      ...ps, path.join(releaseScripts, "verify-release.ps1"), "-PackageDir", releasePkgDir, ...args,
    ], psOpts);
    assert.match(verifyPackage("-ExpectedTarget", x64Target), /PASS: verified agyrs/);
    // The default check must also reject a non-x64 PE before starting it.
    const wrongMachine = fs.readFileSync(pkgSiblingBin);
    wrongMachine.writeUInt16LE(0x014c, wrongMachine.readUInt32LE(0x3c) + 4);
    try {
      fs.writeFileSync(pkgSiblingBin, wrongMachine);
      assert.throws(() => verifyPackage(), /PE machine mismatch/);
    } finally {
      fs.copyFileSync(binPath, pkgSiblingBin);
    }
    assert.ok(fs.existsSync(path.join(releasePkgDir, "codex", "hooks.json")));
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

    // Simulate a same-version engine returning the legacy empty decision in the copied installer.
    const codexScript = path.join(releasePkgDir, "scripts", "sync-codex.ps1");
    const originalScript = fs.readFileSync(codexScript);
    const legacyTarget = {
      repoRoot: releasePkgDir, cwd: callerCwd, pluginDir: relPluginDir, marketOnly: true,
      codexDir: path.join(baseTmp, "legacy-market"), hostTarget: "Codex",
    };
    // Observe the real binary's schema through the copied installer's dry-run probe.
    try {
      fs.appendFileSync(codexScript, `
        $readSchema = (Get-Command Read-CandidateSchema).ScriptBlock
        function Read-CandidateSchema($Image, $ProbeArgs, $HostProfile, $ServerEnv) {
          $schema = & $readSchema $Image $ProbeArgs $HostProfile $ServerEnv
          $read = $schema.tools | Where-Object name -eq 'read_slices'
          Write-Host "read maximum=$($read.inputSchema.properties.max_chars.maximum)"
          return $schema
        }
      `);
      const probe = { ...legacyTarget, dryRun: true, binPath: pkgSiblingBin };
      assert.match(runSync(probe, { AGYRS_OUTPUT_PROFILE: "invalid-parent" }), /read maximum=32768/);
      assert.match(runSync(probe, { AGYRS_READ_EXPAND: "0" }), /read maximum=16384/);
      assert.match(runSync(probe, { AGYRS_MAX_INLINE_BYTES: "4096" }), /read maximum=4096/);
    } finally {
      fs.writeFileSync(codexScript, originalScript);
    }
    try {
      fs.appendFileSync(codexScript, `
        function Invoke-PluginEngine($Image, $Arguments, $HostProfile, $ServerEnv, $StdinText) {
          if (($Arguments -join ' ') -ne 'hook-codex PreToolUse') { throw 'Unexpected legacy probe' }
          [pscustomobject]@{ ExitCode = 0; Stdout = '{}' }
        }
      `);
      assert.match(runSync({ ...legacyTarget, dryRun: true }), /Would sync/);
      assert.throws(() => runSync({ ...legacyTarget, dryRun: true, binPath: pkgSiblingBin }), /Codex direct launch requires/);
      assert.throws(() => runSync({ ...legacyTarget, hostTarget: "All" }), /Codex direct launch requires/);
      assert.equal(fs.existsSync(expectedAbsPluginDir), false);
      assert.equal(fs.existsSync(legacyTarget.codexDir), false);
    } finally {
      fs.writeFileSync(codexScript, originalScript);
    }

    const releaseInstallOut = runSync({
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
    // An earlier installation of the same version can contain a different build.
    const verifyZip = { repoRoot: releasePkgDir, cwd: callerCwd, pluginDir: relPluginDir, verify: true };
    try {
      fs.appendFileSync(pkgSiblingBin, "different build");
      assert.throws(() => runSync(verifyZip), /Binary SHA-256 mismatch against .*release-pkg/);
      assert.match(runSync({ ...verifyZip, binPath }), /agyrs install verify PASSED/);
    } finally {
      fs.copyFileSync(binPath, pkgSiblingBin);
    }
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
    assert.equal(fs.existsSync(path.join(expectedAbsPluginDir, "bin", "agyrs-shell.exe")), false);
    assert.deepEqual(Object.keys(relMcp.mcpServers), ["agyrs"]);
    const { parsed: relHooks } = readJsonNoBom(path.join(expectedAbsPluginDir, "hooks.json"));
    assert.equal(
      relHooks["agyrs-snapshot"].SessionStart[0].command,
      `"${expectedAbsBin}" session-start`,
    );

    // Unmodified default rule auto-upgrades cleanly when upstream package rule updates.
    const ruleFileInPkg = "AGENTS.windows.md";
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
    const ruleAutoUpgradeOut = runSync({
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
    // Interpose on the real rename in the disposable release copy, after staging and preflight.
    const guards = path.join(releasePkgDir, "scripts", "test-guards.ps1");
    const originalGuards = fs.readFileSync(guards);
    const originalExeHash = sha256File(expectedAbsBin);
    const originalMcpHash = sha256File(path.join(expectedAbsPluginDir, "mcp_config.json"));
    let rollbackFaultInjected = false;
    try {
      fs.appendFileSync(guards, `
        function Move-Item {
          [CmdletBinding()] param($LiteralPath, $Destination, [switch]$Force)
          Microsoft.PowerShell.Management\\Move-Item @PSBoundParameters
          if ($LiteralPath -ne $TargetExe) { return }
          if ([IO.File]::Exists($LiteralPath) -or -not [IO.File]::Exists($Destination)) { throw 'Old image not moved' }
          if ($env:S11_COMPETING_PUBLISHER) {
            [IO.File]::WriteAllText($LiteralPath, 'concurrent publication')
            return
          }
          [IO.File]::Move("$LiteralPath.new.$PID", "$LiteralPath.interrupted")
          Write-Host "S11 interrupted final move after backup"
        }
      `);
      assert.throws(
        () => runSync({ repoRoot: releasePkgDir, cwd: callerCwd, pluginDir: relPluginDir }),
        err => err.status !== 0 && /S11 interrupted final move after backup/.test(err.stdout),
      );
      assert.equal(sha256File(expectedAbsBin + ".interrupted"), sha256File(binPath));
      assert.equal(sha256File(expectedAbsBin), originalExeHash);
      assert.equal(sha256File(path.join(expectedAbsPluginDir, "mcp_config.json")), originalMcpHash);
      assert.ok(!fs.readdirSync(path.dirname(expectedAbsBin)).some(name => /^agyrs\.exe\.(old|new)\./.test(name)));
      assert.match(execFileSync(expectedAbsBin, ["--version"], { env: isolatedEnv, encoding: "utf8" }), /^agyrs \d+\.\d+\.\d+/);
      rollbackFaultInjected = true;

      const competing = path.join(baseTmp, "concurrent plugin");
      const competingBin = path.join(competing, "bin", binName);
      fs.mkdirSync(path.dirname(competingBin), { recursive: true });
      fs.copyFileSync(expectedAbsBin, competingBin);
      assert.throws(
        () => runSync({ repoRoot: releasePkgDir, pluginDir: competing }, { S11_COMPETING_PUBLISHER: "1" }),
        /Cannot restore/,
      );
      assert.equal(fs.readFileSync(competingBin, "utf8"), "concurrent publication");
      const backup = fs.readdirSync(path.dirname(competingBin)).filter(name => name.startsWith("agyrs.exe.old."));
      assert.equal(backup.length, 1);
      assert.equal(sha256File(path.join(path.dirname(competingBin), backup[0])), originalExeHash);

      // A previous process stopped after renaming the executable. Block config replacement on retry.
      const interrupted = path.join(baseTmp, "interrupted plugin");
      const oldImage = path.join(interrupted, "bin", "agyrs.exe.old.123");
      const registration = path.join(interrupted, "mcp_config.json");
      fs.mkdirSync(path.dirname(oldImage), { recursive: true });
      fs.copyFileSync(expectedAbsBin, oldImage);
      const oldConfig = JSON.stringify({ mcpServers: { agyrs: { command: expectedAbsBin, args: ["--hot-reload", "--ipc"] } } });
      fs.writeFileSync(registration, oldConfig);
      fs.appendFileSync(guards, `
        $configReader = [IO.File]::Open((Join-Path $PluginDir 'mcp_config.json'), 'Open', 'Read', 'Read')
      `);
      assert.throws(
        () => runSync({ repoRoot: releasePkgDir, pluginDir: interrupted }),
        err => err.status !== 0 && /Updating MCP configuration/.test(err.stdout) && /Replace/.test(err.stderr),
      );
      assert.equal(sha256File(oldImage), originalExeHash);
      assert.equal(fs.readFileSync(registration, "utf8"), oldConfig);
    } finally {
      fs.writeFileSync(guards, originalGuards);
    }

    checkSyncRecovery({ repoRoot: releasePkgDir, baseTmp, runSync, isolatedEnv, sha256File });

    const pkgSkill = path.join(releasePkgDir, "skills", "agyrs-edit-shell", "SKILL.md");
    fs.appendFileSync(pkgSkill, "\nChanged without a matching binary.\n");
    const previousManifest = sha256File(path.join(expectedAbsPluginDir, ".install-manifest.json"));
    assert.throws(() => runSync({ repoRoot: releasePkgDir, cwd: callerCwd, pluginDir: relPluginDir }), /skill source mismatch/);
    const staleMarket = path.join(baseTmp, "stale-codex-market");
    assert.throws(() => runSync({
      repoRoot: releasePkgDir, cwd: callerCwd, pluginDir: relPluginDir,
      hostTarget: "Codex", marketOnly: true, codexDir: staleMarket,
    }), /Codex skill source mismatch/);
    assert.equal(fs.existsSync(staleMarket), false);
    assert.equal(sha256File(path.join(expectedAbsPluginDir, ".install-manifest.json")), previousManifest);

    // 6. A locked, invalid source must fail preflight without disturbing the current image.
    {
      const originalHash = sha256File(targetBin);
      const lockedSourceExe = path.join(baseTmp, "unreadable-source.exe");
      fs.writeFileSync(lockedSourceExe, "corrupted-locked-payload", "utf8");

      sourceLockHolder = await spawnExclusiveFileLockWindows(lockedSourceExe, isolatedEnv);

      let copyErr = null;
      try {
        runSync({ repoRoot, pluginDir, binPath: lockedSourceExe, skipShell: true });
      } catch (err) {
        copyErr = err;
      } finally {
        await stopChild(sourceLockHolder);
        sourceLockHolder = null;
      }

      assert.ok(copyErr, "Expected sync-plugin.ps1 to fail when source binary is exclusively locked");
      assert.notEqual(copyErr.status, 0, "Expected non-zero exit code on binary copy failure");
      assert.ok(fs.existsSync(targetBin), "Preflight must leave the original executable in place");
      assert.equal(
        sha256File(targetBin),
        originalHash,
        "Failed preflight must not change the installed binary",
      );
      const binEntriesAfterRollback = fs.readdirSync(path.join(pluginDir, "bin"));
      assert.equal(
        binEntriesAfterRollback.some((name) => name.startsWith("agyrs.exe.old.")),
        false,
        `Preflight must not create an .old.* backup, saw: ${binEntriesAfterRollback.join(", ")}`,
      );
      const verOut = execFileSync(targetBin, ["--version"], {
        env: isolatedEnv,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
      });
      assert.match(verOut.trim(), /^agyrs \d+\.\d+\.\d+$/);
    }

    // 7. Unified Windows install, filtered upgrade, locked old executable and installer verification.
    let windowsUnifiedTested = false;
    let shellLockHolder = null;
    {
      try {
        const repoWinRuleRaw = fs.readFileSync(
          path.join(repoRoot, "plugin", "rules", "AGENTS.windows.md"),
          "utf8",
        );
        const expectedSkill = (skill, args = [], hostProfile = "antigravity") => JSON.parse(execFileSync(binPath, ["schema", "--skills", ...args], {
          env: { ...isolatedEnv, AGYRS_HOST_PROFILE: hostProfile }, encoding: "utf8",
        })).skills[skill].text;

        const unifiedDir = path.join(baseTmp, "agyrs $& $$ unified dir");
        const unifiedCodeBin = path.join(unifiedDir, "bin", "agyrs.exe");
        const unifiedShellBin = path.join(unifiedDir, "bin", "agyrs-shell.exe");
        const unifiedMcpPath = path.join(unifiedDir, "mcp_config.json");
        const unifiedCodeSkillPath = path.join(unifiedDir, "skills", "agyrs-code-intel", "SKILL.md");
        const unifiedEditShellSkillPath = path.join(unifiedDir, "skills", "agyrs-edit-shell", "SKILL.md");
        const catalog = JSON.parse(execFileSync(binPath, ["schema", "--manifest"], {
          env: isolatedEnv, encoding: "utf8",
        }));
        const checkRouting = (enabled, required, readOnly = false) => {
          const rule = readManagedRule(unifiedDir);
          assert.equal(/\bRead-only MCP\b/i.test(rule), readOnly, rule);
          // A word in prose, such as "changes", is not a tool recommendation.
          for (const { name } of catalog.tools) {
            if (!enabled.includes(name)) assert.doesNotMatch(rule, new RegExp("`" + name + "\\b"));
          }
          for (const name of required) assert.match(rule, new RegExp("`" + name + "\\b"));
          return rule;
        };

        runSync({
          repoRoot,
          pluginDir: unifiedDir,
          binPath,
        });

        assert.ok(fs.existsSync(unifiedCodeBin), "Missing unified agyrs.exe");
        assert.equal(fs.existsSync(unifiedShellBin), false, "Only agyrs.exe is delivered");
        assert.equal(
          fs.readFileSync(unifiedCodeSkillPath, "utf8"),
          expectedSkill("agyrs-code-intel"),
          "Unified bundle should sync Antigravity-scoped skills/agyrs-code-intel/SKILL.md",
        );
        assert.equal(
          fs.readFileSync(unifiedEditShellSkillPath, "utf8"),
          expectedSkill("agyrs-edit-shell"),
          "Unified bundle should only advertise the selected shell tools",
        );
        assert.equal(
          readManagedRule(unifiedDir),
          repoWinRuleRaw,
          "Unified bundle should install plugin/rules/AGENTS.windows.md into rules/AGENTS.md",
        );

        const { parsed: unifiedMcp } = readJsonNoBom(unifiedMcpPath);
        assert.equal(unifiedMcp.mcpServers.agyrs.command, unifiedCodeBin);
        assert.deepEqual(Object.keys(unifiedMcp.mcpServers), ["agyrs"]);
        const server = unifiedMcp.mcpServers.agyrs;
        assert.deepEqual(server.tools, { ...mcpJson.mcpServers[serviceName].tools, exec: { eager: true } });
        checkEagerUpgrade(unifiedDir, unifiedMcpPath, unifiedMcp);
        assert.ok(server.args.includes("--ipc"), `Unified install must enable --ipc by default: ${JSON.stringify(server.args)}`);
        const { raw: unifiedHooksRaw, parsed: unifiedHooks } = readJsonNoBom(path.join(unifiedDir, "hooks.json"));
        assert.ok(!unifiedHooksRaw.includes("__AGYRS_BIN_CMD__"), "Unrendered __AGYRS_BIN_CMD__ placeholder in unified hooks.json");
        assert.deepEqual(
          Object.keys(unifiedHooks),
          ["agyrs-snapshot", "agyrs-guard", "agyrs-invalidate", "agyrs-notice"],
        );
        assert.deepEqual(
          Object.values(unifiedHooks).flatMap(Object.keys),
          ["SessionStart", "PreToolUse", "PostToolUse", "PreInvocation"],
        );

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
            "-HostTarget",
            "Antigravity",
            "-Verify",
            "-PluginDir",
            unifiedDir,
          ],
          { cwd: repoRoot, env: isolatedEnv, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
        );
        assert.ok(
          verifySwitchOut.includes("agyrs install verify PASSED"),
          `Expected sync-plugin.ps1 -Verify to pass, got:\n${verifySwitchOut}`,
        );

        const codeSkillInUnified = unifiedCodeSkillPath;
        const hookPath = path.join(unifiedDir, "hooks.json");
        const badHooks = [
          [null, "Missing hooks.json"],
          ["null", "must contain an object"],
          [unifiedHooksRaw.replace("hook-post-tool", "wrong-subcommand"), "hook-post-tool"],
          [unifiedHooksRaw.replace("edit_file|write_file", "write_file"), "requires matcher"],
          [unifiedHooksRaw.replace("agyrs.exe", "other.exe"), "session-start"],
        ];
        try {
          for (const [contents, message] of badHooks) {
            if (contents === null) fs.unlinkSync(hookPath);
            else fs.writeFileSync(hookPath, contents);
            assert.throws(() => runVerifyInstall(["--plugin-dir", unifiedDir, "--json"]),
              (err) => JSON.parse(err.stdout).errors.some((error) => error.includes(message)));
          }
        } finally {
          fs.writeFileSync(hookPath, unifiedHooksRaw);
        }
        const origCodeSkill = fs.readFileSync(codeSkillInUnified, "utf8");
        fs.writeFileSync(codeSkillInUnified, `${origCodeSkill}\n<!-- tampered -->\n`, "utf8");
        let tamperErr = null;
        try {
          runVerifyInstall(["--plugin-dir", unifiedDir, "--json"]);
        } catch (err) {
          tamperErr = err;
        } finally {
          fs.writeFileSync(codeSkillInUnified, origCodeSkill, "utf8");
        }
        assert.ok(tamperErr, "verify-install.mjs must fail when a synced skill is tampered");
        assert.notEqual(tamperErr.status, 0);
        const tamperReport = JSON.parse(String(tamperErr.stdout || "{}"));
        assert.equal(tamperReport.ok, false);
        assert.ok(
          tamperReport.errors.some((e) => e.includes("skills/agyrs-code-intel/SKILL.md")),
          `Expected tampered file path in verify errors: ${JSON.stringify(tamperReport.errors)}`,
        );
        assert.ok(
          tamperReport.errors.some((e) => e.includes("bundle_sha256 mismatch")),
          `Expected bundle_sha256 mismatch in verify errors: ${JSON.stringify(tamperReport.errors)}`,
        );

        // A v5 registration may mix CLI-only and retired tools in either CSV form.
        const customUnified = {
          marker: "preserve",
          mcpServers: {
            agyrs: {
              command: unifiedCodeBin,
              args: ["--tools=batch_search,apply_edits,log_read,doctor,diff_impact,job_write,repo_map", "--eager-tools", "batch_search,doctor,dep_graph,job_write,repo_map", "--hot-reload", "--ipc"],
              env_vars: ["AGYRS_HOT_RELOAD"],
              env: {
                AGYRS_MAX_INLINE_BYTES: "9800",
                AGYRS_HOT_RELOAD: "1",
                AGYRS_SHELL_COMPACT_DEFAULT: "1",
                AGYRS_SHELL_STRUCTURED_CONTENT: "0",
                AGYRS_SHELL_REQUIRE_CWD: "0",
                AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: "9216",
                AGYRS_SHELL_SCRUB_ENV: "1",
              },
              tools: { batch_search: { eager: true }, doctor: { eager: true }, diff_impact: { eager: true }, job_write: { eager: true }, repo_map: { eager: true } },
            },
            unrelated: { command: process.execPath },
          },
        };
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(customUnified));
        const migrationPreview = runSync({ repoRoot, pluginDir: unifiedDir, binPath, dryRun: true });
        assert.match(migrationPreview, /Rule action: upgrade default/);
        assert.equal(readManagedRule(unifiedDir), repoWinRuleRaw);
        assert.match(migrationPreview, /change mcpServers\.agyrs\.args/);
        assert.match(migrationPreview, /remove mcpServers\.agyrs\.tools\.doctor\.eager/);
        assert.match(migrationPreview, /remove mcpServers\.agyrs\.tools\.job_write\.eager/);
        assert.match(migrationPreview, /remove mcpServers\.agyrs\.tools\.repo_map\.eager/);
        assert.doesNotMatch(migrationPreview, /mcpServers\.unrelated/);
        assert.deepEqual(readJsonNoBom(unifiedMcpPath).parsed, customUnified);
        const secretPath = path.join(baseTmp, "preview-private-value");
        const envPreview = runSync({ repoRoot, pluginDir: unifiedDir, binPath, shellBashPath: secretPath, dryRun: true });
        assert.match(envPreview, /add mcpServers\.agyrs\.env\.AGYRS_BASH \(redacted\)/);
        assert.ok(!envPreview.includes("preview-private-value"));
        runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        const updatedUnified = readJsonNoBom(unifiedMcpPath).parsed;
        assert.equal(updatedUnified.marker, "preserve");
        assert.deepEqual(updatedUnified.mcpServers.agyrs.args, [
          "--tools=batch_search,apply_edits,log_read", "--eager-tools", "batch_search", "--ipc",
        ]);
        assert.equal(updatedUnified.mcpServers.agyrs.env.AGYRS_HOT_RELOAD, undefined);
        assert.equal(updatedUnified.mcpServers.agyrs.tools.doctor, undefined);
        assert.equal(updatedUnified.mcpServers.agyrs.tools.diff_impact, undefined);
        assert.equal(updatedUnified.mcpServers.agyrs.tools.job_write, undefined);
        assert.equal(updatedUnified.mcpServers.agyrs.tools.repo_map, undefined);
        assert.deepEqual(updatedUnified.mcpServers.agyrs.env_vars, []);
        assert.equal(updatedUnified.mcpServers.agyrs.env.AGYRS_SHELL_REQUIRE_CWD, "0");
        assert.equal(updatedUnified.mcpServers.unrelated.command, process.execPath);
        const customTools = ["--tools=batch_search,apply_edits,log_read"];
        assert.equal(fs.readFileSync(unifiedCodeSkillPath, "utf8"), expectedSkill("agyrs-code-intel", customTools));
        assert.equal(fs.readFileSync(unifiedEditShellSkillPath, "utf8"), expectedSkill("agyrs-edit-shell", customTools));
        assert.match(fs.readFileSync(unifiedEditShellSkillPath, "utf8"), /log_read/);
        assert.doesNotMatch(fs.readFileSync(unifiedEditShellSkillPath, "utf8"), /exec_batch|verify_cwd|rename_symbol/);
        const subset = ["batch_search", "apply_edits", "log_read"];
        checkRouting(subset, subset);

        // Unknown or blank -ShellTools fails fast before mutating disk.
        for (const badTools of ["exec,totally_unknown_tool", " , ", "exec,job_write"]) {
          let invalidToolErr = null;
          try {
            runSync({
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

        const retiredOnly = { ...customUnified.mcpServers.agyrs, args: ["--tools", "job_write", "--ipc"] };
        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ mcpServers: { agyrs: retiredOnly } }));
        assert.throws(() => runSync({ repoRoot, pluginDir: unifiedDir, binPath }), /job_write.*retired/i);
        assert.deepEqual(readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs, retiredOnly);

        const retiredRepoMapOnly = { ...customUnified.mcpServers.agyrs, args: ["--tools", "repo_map", "--ipc"] };
        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ mcpServers: { agyrs: retiredRepoMapOnly } }));
        assert.throws(() => runSync({ repoRoot, pluginDir: unifiedDir, binPath }), /repo_map.*retired/i);
        assert.deepEqual(readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs, retiredRepoMapOnly);

        // A profile change must preserve each repeatable directory option and its operand.
        const directoryArgs = ["--writable-dir", baseTmp, "--writable-dir", unifiedDir,
          "--read-only-dir", baseTmp, "--read-only-dir", unifiedDir];
        updatedUnified.mcpServers.agyrs.args.push(...directoryArgs);
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(updatedUnified));

        // A normal resync preserves the effective code-only profile in both the manifest and skills.
        runSync({ repoRoot, pluginDir: unifiedDir, binPath, skipShell: true });
        const codeOnlyConfig = fs.readFileSync(unifiedMcpPath, "utf8");
        const codeTools = ["batch_search", "apply_edits"];
        const filteredRule = checkRouting(codeTools, codeTools);
        runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        assert.equal(readManagedRule(unifiedDir), filteredRule);
        assert.equal(fs.readFileSync(unifiedMcpPath, "utf8"), codeOnlyConfig);
        assert.equal(readJsonNoBom(unifiedManifestPath).parsed.mode, "code-only");
        const filteredTools = ["--profile", "code", "--tools", "batch_search,apply_edits"];
        assert.equal(fs.readFileSync(unifiedCodeSkillPath, "utf8"), expectedSkill("agyrs-code-intel", filteredTools));
        assert.equal(fs.readFileSync(unifiedEditShellSkillPath, "utf8"), expectedSkill("agyrs-edit-shell", filteredTools));
        assert.doesNotMatch(fs.readFileSync(unifiedEditShellSkillPath, "utf8"), /log_read|exec_batch|verify|rename_symbol/);
        const staleCode = JSON.parse(codeOnlyConfig);
        staleCode.mcpServers.agyrs.args[3] += ",job_write,repo_map";
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(staleCode));
        runSync({ repoRoot, pluginDir: unifiedDir, binPath, skipShell: true });
        assert.deepEqual(readJsonNoBom(unifiedMcpPath).parsed, JSON.parse(codeOnlyConfig));
        const codeOnlyTools = JSON.parse(codeOnlyConfig).mcpServers.agyrs.args;
        assert.equal(codeOnlyTools.includes("--hot-reload"), false);
        assert.deepEqual(codeOnlyTools.slice(-directoryArgs.length), directoryArgs);
        assert.deepEqual(codeOnlyTools.slice(0, 4), ["--profile", "code", "--tools", "batch_search,apply_edits"]);

        // Removing only apply_edits still permits semantic edits, rollback and execution.
        const withoutApply = catalog.profiles.all.filter(name => name !== "apply_edits");
        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ mcpServers: { agyrs: {
          command: unifiedCodeBin, args: ["--tools", withoutApply.join(","), "--eager-tools", "none", "--ipc"],
        } } }));
        runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        checkRouting(withoutApply, ["rename_symbol", "code_actions", "checkpoint", "exec", "exec_batch"]);

        // --read-only resync with explicit -ShellTools strips mutating tools and eager entries cleanly.
        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ mcpServers: {
          agyrs: {
            command: unifiedCodeBin,
            args: ["--read-only", "--ipc"],
            tools: { batch_search: { eager: true }, apply_edits: { eager: true }, exec: { eager: true } },
          },
        }}));
        runSync({ repoRoot, pluginDir: unifiedDir, binPath, shellTools: "exec,log_read" });
        const { parsed: resyncedRo } = readJsonNoBom(unifiedMcpPath);
        assert.ok(resyncedRo.mcpServers.agyrs.args.includes("--read-only"));
        const roTools = resyncedRo.mcpServers.agyrs.args[resyncedRo.mcpServers.agyrs.args.indexOf("--tools") + 1].split(",");
        assert.equal(roTools.includes("apply_edits"), false);
        assert.equal(roTools.includes("code_actions"), false);
        assert.ok(roTools.includes("inspect"));
        assert.ok(roTools.includes("changes"));
        assert.equal(roTools.includes("exec"), false);
        assert.ok(roTools.includes("log_read"));
        const readOnlyRule = checkRouting(roTools, ["batch_search", "log_read"], true);
        assert.deepEqual(Object.keys(resyncedRo.mcpServers.agyrs.tools || {}), ["batch_search"]);
        const inspectionSkill = fs.readFileSync(unifiedEditShellSkillPath, "utf8");
        assert.match(inspectionSkill, /^---\nname: agyrs-edit-shell\n/);
        assert.match(inspectionSkill, /log_read/);
        assert.doesNotMatch(inspectionSkill, /apply_edits|exec_batch|verify_cwd/);

        // A flag-only change leaves tools, skills and all managed hashes intact.
        // Only an independent rendering from the registration can detect this drift.
        const sourceCheck = () => runVerifyInstall(["--plugin-dir", unifiedDir, "--check-source", "--json"]);
        assert.equal(JSON.parse(sourceCheck()).ok, true);
        // The verifier starts in repoRoot, but only the registered cwd contains this workspace.
        const relativeRoot = structuredClone(resyncedRo);
        relativeRoot.mcpServers.agyrs.cwd = baseTmp;
        relativeRoot.mcpServers.agyrs.args.push("--workspace", path.basename(unifiedDir), "--read-only-dir", "skills");
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(relativeRoot));
        assert.equal(JSON.parse(sourceCheck()).ok, true);
        const missingDir = structuredClone(resyncedRo);
        missingDir.mcpServers.agyrs.args.push("--read-only-dir", path.join(baseTmp, "missing-protected-dir"));
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(missingDir));
        assert.throws(sourceCheck, err => {
          const report = JSON.parse(err.stdout);
          return err.status === 1 && report.source.source_bundle_sha256 === null &&
            report.errors.some(issue => issue.includes("--read-only-dir")) &&
            !report.errors.some(issue => /rules\/AGENTS\.md|skills\//.test(issue));
        });
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(resyncedRo));
        const ruleManifestPath = path.join(unifiedDir, ".install-manifest.json");
        const ruleManifest = fs.readFileSync(ruleManifestPath, "utf8");
        try {
          fs.writeFileSync(ruleManifestPath, JSON.stringify({ ...JSON.parse(ruleManifest), rules_customized: true }));
          assert.throws(sourceCheck, err => err.status === 1 &&
            JSON.parse(err.stdout).errors.some(issue => issue.includes("matches its managed baseline")));
        } finally {
          fs.writeFileSync(ruleManifestPath, ruleManifest);
        }
        const writable = structuredClone(resyncedRo);
        writable.mcpServers.agyrs.args = writable.mcpServers.agyrs.args.filter(arg => arg !== "--read-only");
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(writable));
        assert.throws(sourceCheck, err => err.status === 1 &&
          JSON.parse(err.stdout).errors.some(issue => issue.includes("rules/AGENTS.md")));

        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ mcpServers: { agyrs: {
          command: unifiedCodeBin, args: ["--profile", "code+verify", "--read-only"],
        } } }));
        const readOnlyPreview = runSync({ repoRoot, pluginDir: unifiedDir, binPath, dryRun: true });
        assert.match(readOnlyPreview, /Rule action: upgrade default/);
        assert.equal(readManagedRule(unifiedDir), readOnlyRule);
        assert.match(readOnlyPreview, /Would remove stale skill: agyrs-edit-shell/);
        assert.doesNotMatch(readOnlyPreview, /Would remove stale skill: agyrs-code-intel/);
        assert.equal(fs.existsSync(unifiedEditShellSkillPath), true);
        runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        assert.equal(fs.existsSync(unifiedEditShellSkillPath), false);
        assert.match(fs.readFileSync(unifiedCodeSkillPath, "utf8"), /verify_delta/);
        checkRouting(catalog.profiles["code+verify"].filter(name => !catalog.read_only_denied_tools.includes(name)),
          ["batch_search", "verify_delta"], true);
        assert.equal(JSON.parse(sourceCheck()).ok, true);

        // Unlike "all", a bare shell profile enables its job tools without an explicit list.
        fs.writeFileSync(unifiedMcpPath, JSON.stringify({ mcpServers: { agyrs: {
          command: unifiedCodeBin, args: ["--profile", "shell", "--read-only"],
        } } }));
        runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        const shellReaders = catalog.profiles.shell.filter(name => !catalog.read_only_denied_tools.includes(name));
        checkRouting(shellReaders, shellReaders, true);
        assert.equal(JSON.parse(sourceCheck()).ok, true);

        // Unified mcp_config.json carrying retired reload settings is cleaned in place while preserving custom args/env.
        const preHotReloadUnified = {
          mcpServers: {
            agyrs: {
              command: unifiedCodeBin,
              args: [
                "--profile",
                "all",
                "--tools",
                "batch_search,apply_edits,quick_outline,read_slices,checkpoint,analyze,exec,exec_batch,log_read",
                "--eager-tools",
                "batch_search,apply_edits,quick_outline,read_slices,exec",
                 "--hot-reload-worker",
              ],
              env: {
                 AGYRS_MAX_INLINE_BYTES: "12000",
                 AGYRS_HOT_RELOAD: "1",
                AGYRS_SHELL_COMPACT_DEFAULT: "1",
                AGYRS_SHELL_STRUCTURED_CONTENT: "0",
                AGYRS_SHELL_REQUIRE_CWD: "1",
                AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: "4096",
              },
              tools: {
                batch_search: { eager: true },
                apply_edits: { eager: true },
                quick_outline: { eager: true },
                read_slices: { eager: true },
                exec: { eager: true },
              },
            },
          },
        };
        fs.writeFileSync(unifiedMcpPath, JSON.stringify(preHotReloadUnified, null, 2) + "\n", "utf8");
        const migratedHotOut = runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        const migratedHotDoc = readJsonNoBom(unifiedMcpPath).parsed;
        assert.equal(
          migratedHotDoc.mcpServers.agyrs.args.includes("--hot-reload"),
          false,
          `Retired --hot-reload must be removed: ${JSON.stringify(migratedHotDoc.mcpServers.agyrs.args)}`,
        );
        assert.equal(migratedHotDoc.mcpServers.agyrs.args.includes("--hot-reload-worker"), false);
        assert.equal(migratedHotDoc.mcpServers.agyrs.env.AGYRS_HOT_RELOAD, undefined);
        assert.deepEqual(migratedHotDoc.mcpServers.agyrs.tools, preHotReloadUnified.mcpServers.agyrs.tools);
        assert.equal(migratedHotDoc.mcpServers.agyrs.args.includes("--ipc"), false);
        assert.equal(migratedHotDoc.mcpServers.agyrs.env.AGYRS_MAX_INLINE_BYTES, "12000");
        assert.equal(migratedHotDoc.mcpServers.agyrs.env.AGYRS_SHELL_DEFAULT_PREVIEW_BYTES, "4096");
        assert.ok(migratedHotOut.includes("NOTICE:") && migratedHotOut.includes("--ipc") && migratedHotOut.includes("4096"));
        assert.doesNotMatch(migratedHotOut, /mcp_config\.json was preserved without overwriting/);

        // A second legacy config is also cleaned in place while emitting the normal upgrade NOTICE.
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
        const staleNoticeOut = runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        const staleCleaned = readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs;
        assert.equal(staleCleaned.args.includes("--hot-reload"), false);
        assert.equal(staleCleaned.args.includes("--hot-reload-worker"), false);
        assert.equal(staleCleaned.env.AGYRS_HOT_RELOAD, undefined);
        assert.ok(
          staleNoticeOut.includes("NOTICE:") &&
            staleNoticeOut.includes("--ipc") &&
            staleNoticeOut.includes("4096") &&
            staleNoticeOut.includes("10200") &&
            staleNoticeOut.includes("AGYRS_SHELL_SCRUB_ENV=0") &&
            staleNoticeOut.includes("-ForceTemplates"),
          `Expected non-destructive upgrade NOTICE for missing --ipc, 4096 preview bytes, and missing AGYRS_SHELL_SCRUB_ENV, got:\n${staleNoticeOut}`,
        );

        // Legacy configs carrying 16384 inline/preview caps keep those user values while
        // retired hot-reload arguments and environment settings are stripped in place.
        const legacy16kRaw =
          JSON.stringify(
            {
              mcpServers: {
                agyrs: {
                  ...preHotReloadUnified.mcpServers.agyrs,
                  args: ["mcp", "--ipc", "--hot-reload"],
                  env: {
                    ...preHotReloadUnified.mcpServers.agyrs.env,
                    AGYRS_MAX_INLINE_BYTES: "16384",
                    AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: "16384",
                    AGYRS_SHELL_SCRUB_ENV: "1",
                    AGYRS_SHELL_REDACT_OUTPUT: "1",
                    AGYRS_INDEX_SHARED: "1",
                    AGYRS_NATIVE_WATCH: "1",
                    AGYRS_INDEX_USN: "1",
                    AGYRS_NATIVE_SCAN: "1",
                    AGYRS_SHELL_DIRECT_SPAWN: "1",
                    AGYRS_SHELL_RISKY: "1",
                    AGYRS_SHELL_BASH: "D:/legacy/bash.exe",
                  },
                },
              },
            },
            null,
            2,
          ) + "\n";
        fs.writeFileSync(unifiedMcpPath, legacy16kRaw, "utf8");
        const legacy16kOut = runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        const legacy16k = readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs;
        assert.equal(legacy16k.args.includes("--hot-reload"), false);
        assert.equal(legacy16k.env.AGYRS_HOT_RELOAD, undefined);
        assert.equal(legacy16k.env.AGYRS_MAX_INLINE_BYTES, "16384");
        assert.equal(legacy16k.env.AGYRS_SHELL_DEFAULT_PREVIEW_BYTES, "16384");
        for (const retired of [
          "AGYRS_INDEX_SHARED",
          "AGYRS_NATIVE_WATCH",
          "AGYRS_INDEX_USN",
          "AGYRS_NATIVE_SCAN",
          "AGYRS_SHELL_DIRECT_SPAWN",
          "AGYRS_SHELL_RISKY",
          "AGYRS_SHELL_REDACT_OUTPUT",
          "AGYRS_SHELL_BASH",
        ]) {
          assert.equal(legacy16k.env[retired], undefined, `${retired} must be removed during sync`);
        }
        assert.equal(legacy16k.env.AGYRS_BASH, "D:/legacy/bash.exe");
        assert.ok(
          legacy16kOut.includes("NOTICE:") &&
            legacy16kOut.includes("AGYRS_MAX_INLINE_BYTES=16384") &&
            legacy16kOut.includes("AGYRS_MAX_INLINE_BYTES=16384 (default is now 10200)") &&
            legacy16kOut.includes("AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=16384") &&
            legacy16kOut.includes("AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=16384 (default is now 10200)") &&
            legacy16kOut.includes("AGYRS_SHELL_REDACT_OUTPUT is ignored") &&
            legacy16kOut.includes("-ForceTemplates"),
          `Expected non-destructive upgrade NOTICE for legacy 16384 inline/preview caps, got:\n${legacy16kOut}`,
        );

        // Both the preserved and rebuilt registration must honor the runtime's blank-value fallback.
        for (const [canonical, opts] of [["  ", {}], ["", { shellTools: "exec,log_read" }], ["D:/canonical/bash.exe", {}]]) {
          const legacy = JSON.parse(legacy16kRaw);
          legacy.mcpServers.agyrs.env.AGYRS_BASH = canonical;
          legacy.mcpServers.agyrs.env_vars = ["AGYRS_HOT_RELOAD", "USERPROFILE"];
          fs.writeFileSync(unifiedMcpPath, JSON.stringify(legacy));
          runSync({ repoRoot, pluginDir: unifiedDir, binPath, ...opts });
          const after = readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs;
          assert.equal(after.env.AGYRS_BASH, canonical.trim() || "D:/legacy/bash.exe");
          assert.equal(after.env.AGYRS_SHELL_BASH, undefined);
          assert.deepEqual(after.env_vars, ["USERPROFILE"]);
        }

        // A legacy AGYRS_HOT_RELOAD setting is removed even when its value was an opt-out.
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
        runSync({ repoRoot, pluginDir: unifiedDir, binPath });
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
        runSync({ repoRoot, pluginDir: unifiedDir, binPath });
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
        assert.equal(strippedOptOutDoc.mcpServers.agyrs.env.AGYRS_HOT_RELOAD, undefined);

        // Up-to-date unified mcp_config.json must not emit the upgrade NOTICE.
        runSync({ repoRoot, pluginDir: unifiedDir, binPath, forceTemplates: true });
        const freshResyncOut = runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        assert.equal(readManagedRule(unifiedDir), repoWinRuleRaw);
        assert.equal(
          freshResyncOut.includes("NOTICE:"),
          false,
          `Up-to-date unified mcp_config.json should not emit upgrade NOTICE, got:\n${freshResyncOut}`,
        );

        let defaultPreserveWithoutScrubErr = null;
        try {
          runSync({ repoRoot, pluginDir: unifiedDir, binPath, preserveEnv: "GH_TOKEN" });
        } catch (err) {
          defaultPreserveWithoutScrubErr = err;
        }
        assert.ok(defaultPreserveWithoutScrubErr, "-PreserveEnv on default AGYRS_SHELL_SCRUB_ENV=0 install should fail fast");

        runSync({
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

        runSync({ repoRoot, pluginDir: unifiedDir, binPath, scrubEnv: false });
        const unscrubbedMcp = readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs;
        assert.equal(unscrubbedMcp.env.AGYRS_SHELL_SCRUB_ENV, "0");
        assert.equal(unscrubbedMcp.env.AGYRS_SHELL_PRESERVE_ENV, undefined);
        const optOutResyncOut = runSync({ repoRoot, pluginDir: unifiedDir, binPath });
        assert.equal(
          optOutResyncOut.includes("AGYRS_SHELL_SCRUB_ENV"),
          false,
          `Explicit AGYRS_SHELL_SCRUB_ENV=0 opt-out must not trigger upgrade NOTICE, got:\n${optOutResyncOut}`,
        );

        let preserveWithoutScrubErr = null;
        try {
          runSync({ repoRoot, pluginDir: unifiedDir, binPath, preserveEnv: "GH_TOKEN" });
        } catch (err) {
          preserveWithoutScrubErr = err;
        }
        assert.ok(preserveWithoutScrubErr, "-PreserveEnv while AGYRS_SHELL_SCRUB_ENV=0 should fail fast");

        runSync({ repoRoot, pluginDir: unifiedDir, binPath, scrubEnv: true, preserveEnv: "GH_TOKEN" });
        const reEnabledScrub = readJsonNoBom(unifiedMcpPath).parsed.mcpServers.agyrs;
        assert.equal(reEnabledScrub.env.AGYRS_SHELL_SCRUB_ENV, "1");
        assert.equal(reEnabledScrub.env.AGYRS_SHELL_PRESERVE_ENV, "GH_TOKEN");

        // Existing code-only profile rejects -ScrubEnv / -PreserveEnv instead of silently ignoring them.
        runSync({ repoRoot, pluginDir: unifiedDir, binPath, skipShell: true });
        for (const badOpts of [{ scrubEnv: true }, { preserveEnv: "GH_TOKEN" }]) {
          let codeOnlyScrubErr = null;
          try {
            runSync({ repoRoot, pluginDir: unifiedDir, binPath, ...badOpts });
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
      destinationChecksTested: true,
      managedFilesRecoveryTested: true,
      windowsUnifiedTested,
      elapsedMs: +(performance.now() - t0).toFixed(1),
    };
  } finally {
    await stopChild(lockHolder);
    await stopChild(sourceLockHolder);
    fs.rmSync(baseTmp, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 });
  }
}
