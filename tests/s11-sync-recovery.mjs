import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { stripVTControlCharacters } from "node:util";

// Include empty directories, dangling links and the separate backing trees.
function treeSnapshot(dir, sha256File) {
  return Object.fromEntries(fs.readdirSync(dir, { withFileTypes: true }).map(entry => {
    const file = path.join(dir, entry.name);
    if (entry.isSymbolicLink()) return [entry.name, fs.readlinkSync(file)];
    return [entry.name, entry.isDirectory() ? treeSnapshot(file, sha256File) : sha256File(file)];
  }));
}

export function checkSyncDestinations({ repoRoot, baseTmp, runSync, sha256File }) {
  const candidate = path.join(repoRoot, "agyrs.exe");
  const marketSource = JSON.parse(fs.readFileSync(path.join(repoRoot, "codex/marketplace.json")));
  const write = (file, contents) => {
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, typeof contents === "string" ? contents : JSON.stringify(contents));
  };
  const fixture = () => {
    const dir = fs.mkdtempSync(path.join(baseTmp, "dest-"));
    const pluginDir = path.join(dir, "plugin");
    const codexDir = path.join(dir, "market");
    const ag = { repoRoot, pluginDir };
    const both = { ...ag, codexDir, hostTarget: "All", marketOnly: true };
    const codex = { ...both, hostTarget: "Codex" };
    const snapshot = () => treeSnapshot(dir, sha256File);
    const reject = (opts, target, reason, env = {}, expected = snapshot()) => {
      let failure;
      try { runSync(opts, env); } catch (err) { failure = err; }
      assert.deepEqual(snapshot(), expected, "Rejected sync changed " + target + " or its peer");
      assert.equal(failure?.status, 1, "Expected sync to refuse " + target);
      // PowerShell wraps paths across lines and inserts a margin.
      const stderr = stripVTControlCharacters(failure.stderr).replace(/[\s|]/g, "");
      assert.ok(stderr.toLowerCase().includes(target.replace(/\s/g, "").toLowerCase()), failure.stderr);
      assert.match(stderr, reason);
      assert.doesNotMatch(failure.stdout, /: committed/);
      return failure.stdout;
    };
    return { dir, ag, both, codex, pluginDir, codexDir, snapshot, reject };
  };

  const invalid = /refus|invalid|unexpected|unknown|dedicated|identity|mismatch|unrecogni|missing|conflict|notan?agyrs/i;
  const linked = /link|junction|reparse/i;
  const probes = [{ dryRun: true }, { verify: true }];
  {
    const { both, ag, pluginDir, reject } = fixture();
    write(path.join(pluginDir, "assets/keep.svg"), "unrelated bytes");
    write(path.join(pluginDir, "LICENSE"), "unrelated license");
    reject(both, pluginDir, invalid);
    for (const mode of probes) reject({ ...ag, ...mode }, pluginDir, invalid);
  }
  {
    const { ag, codex, both, pluginDir, codexDir, reject } = fixture();
    const absent = /notinstalled|missing|notfound|doesnotexist/i;
    reject({ ...ag, verify: true }, pluginDir, absent);
    fs.mkdirSync(codexDir);
    reject({ ...codex, verify: true }, codexDir, absent);
    write(path.join(codexDir, ".agents/plugins/marketplace.json"), marketSource);
    write(path.join(codexDir, "plugins/agyrs/.codex-plugin/plugin.json"), { name: "agyrs", version: "1.0.0" });
    reject({ ...both, verify: true }, pluginDir, absent);
  }
  {
    const { dir, both, pluginDir, codexDir, reject } = fixture();
    const real = path.join(dir, "real");
    fs.mkdirSync(real);
    fs.symlinkSync(real, pluginDir, "junction");
    both.pluginDir = path.join(pluginDir, "fresh/ag");
    both.codexDir = path.join(real, "fresh/ag/market");
    reject(both, real, /conflict/i);
    both.codexDir = path.join(real, "fresh", path.basename(codexDir));
    assert.match(runSync(both), /Codex marketplace: committed/);
    assert.equal(sha256File(path.join(both.pluginDir, "bin/agyrs.exe")), sha256File(candidate));
    assert.equal(sha256File(path.join(both.codexDir, "plugins/agyrs/bin/agyrs.exe")), sha256File(candidate));
  }
  {
    const { ag, pluginDir, reject } = fixture();
    const manifest = path.join(pluginDir, "plugin.json");
    fs.mkdirSync(path.join(pluginDir, "bin"), { recursive: true });
    fs.copyFileSync(candidate, path.join(pluginDir, "bin/agyrs.exe"));
    for (const contents of ['{"bad":', { name: "another" }, { name: ["agyrs"] }]) {
      write(manifest, contents);
      reject(ag, pluginDir, invalid);
    }
  }
  {
    const { ag, pluginDir, reject } = fixture();
    fs.mkdirSync(path.join(pluginDir, "bin"), { recursive: true });
    fs.copyFileSync(candidate, path.join(pluginDir, "bin/agyrs.exe.old.123"));
    reject(ag, pluginDir, invalid);
    write(path.join(pluginDir, "mcp_config.json"), { mcpServers: { other: { command: "other.exe" } } });
    reject(ag, pluginDir, invalid);
  }
  {
    const { ag, pluginDir } = fixture();
    fs.mkdirSync(path.join(pluginDir, "bin"), { recursive: true });
    fs.copyFileSync(candidate, path.join(pluginDir, "bin/agyrs-shell.exe"));
    assert.match(runSync(ag), /Antigravity local: committed/);
    assert.equal(sha256File(path.join(pluginDir, "bin/agyrs.exe")), sha256File(candidate));
  }
  {
    const { ag, both, codex, codexDir, reject } = fixture();
    const market = path.join(codexDir, ".agents/plugins/marketplace.json");
    const manifest = path.join(codexDir, "plugins/agyrs/.codex-plugin/plugin.json");
    write(path.join(codexDir, "keep.txt"), "not a marketplace");
    reject(codex, codexDir, invalid);
    write(market, { ...marketSource, name: "another" });
    reject(both, codexDir, invalid);
    const wrongSource = structuredClone(marketSource);
    wrongSource.plugins[0].source.path = "./plugins/other";
    write(market, wrongSource);
    reject(both, codexDir, invalid);
    write(market, marketSource);
    reject({ ...ag, pluginDir: codexDir }, codexDir, invalid);
    write(manifest, { name: "other", version: "1.0.0" });
    reject(both, codexDir, invalid);
    for (const mode of probes) reject({ ...codex, ...mode }, codexDir, invalid);
    for (const version of ["", "1.0.00", "1.0.1-.."]) {
      write(manifest, { name: "agyrs", version });
      reject(both, codexDir, invalid);
    }
  }
  {
    const { both, codexDir, reject } = fixture();
    write(path.join(codexDir, ".agents/plugins/marketplace.json"), marketSource);
    write(path.join(codexDir, "plugins/agyrs"), "not a plugin directory");
    reject(both, codexDir, invalid);
  }
  for (const host of ["Antigravity", "Codex"]) {
    const { dir, ag, codex, pluginDir, codexDir, reject } = fixture();
    const outside = path.join(dir, "external");
    const root = host === "Codex" ? codexDir : pluginDir;
    if (host === "Codex") write(path.join(outside, ".agents/plugins/marketplace.json"), marketSource);
    else write(path.join(outside, "plugin.json"), { name: "agyrs" });
    fs.symlinkSync(outside, root, "junction");
    const opts = host === "Codex" ? codex : ag;
    for (const mode of [{}, ...probes]) reject({ ...opts, ...mode }, root, linked);
  }
  {
    const { dir, both, codexDir, reject } = fixture();
    const outside = path.join(dir, "external");
    write(path.join(outside, "logo.svg"), "must survive");
    write(path.join(codexDir, ".agents/plugins/marketplace.json"), marketSource);
    write(path.join(codexDir, "plugins/agyrs/.codex-plugin/plugin.json"), { name: "agyrs", version: "1.0.0" });
    fs.symlinkSync(outside, path.join(codexDir, "plugins/agyrs/assets"), "junction");
    reject(both, codexDir, linked);
  }
  {
    const { dir, ag, pluginDir, reject } = fixture();
    const outside = path.join(dir, "external");
    const manifest = path.join(pluginDir, "plugin.json");
    write(path.join(outside, "plugin.json"), { name: "agyrs" });
    fs.mkdirSync(pluginDir);
    try {
      fs.symlinkSync(path.join(outside, "plugin.json"), manifest, "file");
    } catch (err) {
      if (err.code !== "EPERM") throw err;
      // Windows without Developer Mode still supports a reparse point at this leaf.
      fs.symlinkSync(outside, manifest, "junction");
    }
    reject(ag, pluginDir, linked);
  }

  // Interpose between initial preflight and the first local write. Identical empty
  // targets have the same content fingerprint, but different directory identities.
  const transaction = path.join(repoRoot, "scripts/sync-transaction.ps1");
  const original = fs.readFileSync(transaction);
  try {
    fs.appendFileSync(transaction, `
      $script:S11Sync = (Get-Command Invoke-SyncPlan -CommandType Function).ScriptBlock
      function Invoke-SyncPlan {
        param($Plan, [scriptblock]$Validate, [scriptblock]$AfterCommit)
        if ($env:S11_LEFT) {
          [IO.Directory]::Move($env:S11_LEFT, "$env:S11_LEFT.saved")
          [IO.Directory]::Move($env:S11_RIGHT, $env:S11_LEFT)
          [IO.Directory]::Move("$env:S11_LEFT.saved", $env:S11_RIGHT)
          Write-Host 'S11 exchanged destinations'
        }
        & $script:S11Sync @PSBoundParameters
      }
    `);
    for (const redirected of [false, true]) {
      const { dir, ag, pluginDir, snapshot, reject } = fixture();
      const other = path.join(dir, "other");
      if (redirected) {
        for (const link of [pluginDir, other]) {
          fs.mkdirSync(link + ".real");
          fs.symlinkSync(link + ".real", link, "junction");
        }
        ag.pluginDir = path.join(pluginDir, "new plugin");
      } else {
        fs.mkdirSync(pluginDir);
        fs.mkdirSync(other);
      }
      const expected = snapshot();
      [expected.plugin, expected.other] = [expected.other, expected.plugin];
      const output = reject(ag, pluginDir, /changed|replaced|moved|redirect/i,
        { S11_LEFT: pluginDir, S11_RIGHT: other }, expected);
      assert.match(output, /S11 exchanged destinations/);
      if (redirected) {
        assert.match(runSync(ag, { S11_LEFT: "" }), /Antigravity local: committed/);
        assert.equal(sha256File(path.join(other + ".real/new plugin/bin/agyrs.exe")), sha256File(candidate));
      }
    }
    {
      const { dir, ag, pluginDir, reject } = fixture();
      const bin = path.join(pluginDir, "bin");
      const other = path.join(dir, "empty");
      write(path.join(pluginDir, "plugin.json"), { name: "agyrs" });
      fs.mkdirSync(bin);
      fs.mkdirSync(other);
      assert.match(reject(ag, bin, /changed|replaced/i,
        { S11_LEFT: bin, S11_RIGHT: other }), /S11 exchanged destinations/);
    }
  } finally {
    fs.writeFileSync(transaction, original);
  }
}

// Interpose only in the disposable release copy. The engine, staging, file
// publication, verification and recovery paths all run in the real script.
const interceptPublication = `
  $script:S11Invoke = (Get-Command Invoke-SyncPlan -CommandType Function).ScriptBlock
  function Invoke-SyncPlan {
    param($Plan, [scriptblock]$Validate, [scriptblock]$AfterCommit)
    $script:S11Mcp = $null
    if ($env:S11_EDIT_RULE) {
      [IO.File]::WriteAllText((Join-Path $Plan.Root 'rules/AGENTS.md'), $env:S11_EDIT_RULE)
    }
    try { & $script:S11Invoke @PSBoundParameters }
    finally {
      if ($script:S11Mcp) {
        try {
          if ($script:S11Mcp.HasExited) { throw 'S11 MCP exited during rollback' }
          $script:S11Mcp.StandardInput.Close()
        } finally {
          try {
            if (-not $script:S11Mcp.WaitForExit(10000)) {
              $script:S11Mcp.Kill()
              [void]$script:S11Mcp.WaitForExit(5000)
              throw 'S11 MCP did not exit on EOF'
            }
          } finally { $script:S11Mcp.Dispose() }
        }
      }
    }
  }
  function Start-S11Mcp([string]$Image) {
    $info = [Diagnostics.ProcessStartInfo]::new($Image, 'mcp')
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $script:S11Mcp = [Diagnostics.Process]::Start($info)
    $script:S11Mcp.StandardInput.WriteLine('{"jsonrpc":"2.0","id":1,"method":"ping"}')
    $reply = $script:S11Mcp.StandardOutput.ReadLineAsync()
    if (-not $reply.Wait(10000)) { throw 'S11 MCP ping timed out' }
    $pong = $reply.Result | ConvertFrom-Json
    if ($pong.id -ne 1 -or $null -eq $pong.result) { throw 'S11 MCP ping failed' }
    Write-Host 'S11 MCP holding published image'
  }

  $script:S11Publish = (Get-Command Publish-SyncItem -CommandType Function).ScriptBlock
  function Publish-SyncItem {
    param($Item)
    if ($Item.Image -and $env:S11_HOLD_OLD_ENGINE -eq '1') { Start-S11Mcp $Item.Path }
    if ($Item.Path -eq $env:S11_FAIL_PATH) {
      if ($Item.Path -eq $TargetHooksConfig) {
        [IO.File]::WriteAllText($TargetHooksConfig, '{"concurrent":true}')
      } else {
        if ($env:S11_EDIT_MCP -eq '1') { [IO.File]::WriteAllText($TargetMcpConfig, '{"concurrent":true}') }
        if ($env:S11_HOLD_NEW_ENGINE -eq '1') { Start-S11Mcp $TargetExe }
        throw "S11 interrupted publication of $($Item.Path)"
      }
    }
    & $script:S11Publish @PSBoundParameters
    if ($Item.Path -eq $TargetMcpConfig -and $env:S11_TAMPER_BACKUP -eq '1') {
      [IO.File]::WriteAllText($Item.Backup, '{"tampered":true}')
      Write-Host "S11 config backup $($Item.Backup)"
      Write-Host "S11 installed config $($Item.After)"
    }
    Write-Host "S11 published $($Item.Path)"
  }
`;

export function checkSyncRecovery({ repoRoot, baseTmp, runSync, isolatedEnv, sha256File }) {
  const pluginDir = path.join(baseTmp, "recover [ag]");
  const codexDir = path.join(baseTmp, "recover market");
  const session = {
    CODEX_HOME: path.join(baseTmp, "recover CLI"),
    S11_FAIL_PATH: "", S11_EDIT_MCP: "", S11_FAIL_CODEX_ADD: "", S11_TAMPER_BACKUP: "",
    S11_HOLD_NEW_ENGINE: "", S11_HOLD_OLD_ENGINE: "", S11_EDIT_RULE: "",
  };
  const ag = { repoRoot, pluginDir };
  const both = { ...ag, codexDir, hostTarget: "All" };
  const codex = { ...both, hostTarget: "Codex" };
  const engine = path.join(pluginDir, "bin/agyrs.exe");
  const hooks = path.join(pluginDir, "hooks.json");
  const mcp = path.join(pluginDir, "mcp_config.json");
  const manifest = path.join(pluginDir, ".install-manifest.json");
  const marketPackage = path.join(codexDir, "plugins/agyrs");
  const marketManifest = path.join(marketPackage, ".codex-plugin/plugin.json");
  const versionFile = path.join(session.CODEX_HOME, "version");
  const transaction = path.join(repoRoot, "scripts/sync-transaction.ps1");
  const original = fs.readFileSync(transaction);
  const digests = dir => Object.fromEntries(fs.readdirSync(dir, { recursive: true })
    .filter(name => fs.statSync(path.join(dir, name)).isFile())
    .map(name => [name, sha256File(path.join(dir, name))]));
  const fail = (opts, fault) => {
    let output;
    assert.throws(() => runSync(opts, { ...session, ...fault }), err => {
      if (err.status !== 1) return false;
      output = stripVTControlCharacters(err.stdout + "\n" + err.stderr);
      return true;
    });
    return output;
  };
  const assertConflict = (output, backup) => {
    assert.match(output, /S11 interrupted publication/);
    assert.match(output, /Cannot restore/);
    assert.match(output, /retry/i);
    // PowerShell can wrap an error across multiple lines with a margin.
    const error = output.slice(output.indexOf("Cannot restore")).replace(/[\s|]/g, "");
    for (const file of [mcp, backup]) {
      assert.ok(error.includes(file.replace(/\s/g, "")), output);
    }
  };

  // A PE overlay makes the previous binary distinguishable and still executable.
  const previous = path.join(baseTmp, "older engine.exe");
  const candidate = path.join(repoRoot, "agyrs.exe");
  fs.copyFileSync(candidate, previous);
  fs.appendFileSync(previous, "S11 old image");
  // A first install must be able to undo bin/ even if a live session pins its image.
  try {
    fs.appendFileSync(transaction, interceptPublication);
    // An edit made before the manifest snapshot is harmless only when rules are skipped.
    const skipped = { ...ag, pluginDir: path.join(baseTmp, "skip rules") };
    const skippedRule = path.join(skipped.pluginDir, "rules/AGENTS.md");
    const baseline = path.join(skipped.pluginDir, ".rules-sha256");
    runSync(skipped, session);
    const defaultHash = sha256File(baseline);
    runSync({ ...skipped, skipRules: true }, { ...session, S11_EDIT_RULE: "user copy" });
    assert.equal(fs.readFileSync(skippedRule, "utf8"), "user copy");
    assert.equal(sha256File(baseline), defaultHash);
    const record = JSON.parse(fs.readFileSync(path.join(skipped.pluginDir, ".install-manifest.json")));
    assert.equal(record.rules_customized, true);
    assert.equal(record.rules_skipped, true);
    assert.equal(record.managed_files["rules/AGENTS.md"], sha256File(skippedRule));
    assert.match(fail({ ...skipped, forceRules: true }, { S11_EDIT_RULE: "newer copy" }), /changed during sync/);
    assert.equal(fs.readFileSync(skippedRule, "utf8"), "newer copy");
    assert.equal(sha256File(baseline), defaultHash);

    const fresh = fail(ag, { S11_FAIL_PATH: manifest, S11_HOLD_NEW_ENGINE: "1" });
    assert.match(fresh, /S11 MCP holding published image/);
    assert.match(fresh, /S11 interrupted publication/);
    assert.match(fresh, /Retained old image/);
    assert.doesNotMatch(fresh, /Cannot restore/);
  } finally {
    fs.writeFileSync(transaction, original);
  }
  const [retained] = fs.readdirSync(pluginDir);
  assert.match(retained, /agyrs\.exe\.old\.undo-/);
  assert.deepEqual(digests(pluginDir), { [retained]: sha256File(candidate) });
  assert.equal(fs.existsSync(path.dirname(engine)), false);
  runSync({ ...both, binPath: previous, toolLoading: "lazy" }, session);
  assert.equal(fs.existsSync(path.join(pluginDir, retained)), false, "retry must clean a released first-install image");
  const oldMarket = digests(codexDir);
  const oldVersion = fs.readFileSync(versionFile, "utf8");
  fs.writeFileSync(path.join(pluginDir, "assets/logo.svg"), "old logo");
  fs.writeFileSync(path.join(pluginDir, "assets/stale.svg"), "stale asset");
  fs.writeFileSync(path.join(pluginDir, "rules/stale.md"), "stale rule");
  const skill = path.join(pluginDir, "skills/agyrs-code-intel/SKILL.md");
  fs.writeFileSync(skill, "previous skill");
  fs.mkdirSync(path.join(pluginDir, "skills/obsolete"));
  fs.writeFileSync(path.join(pluginDir, "skills/obsolete/SKILL.md"), "obsolete");
  fs.unlinkSync(path.join(pluginDir, "LICENSE"));
  const before = digests(pluginDir);
  const upgrade = { ...ag, toolLoading: "eager", readPreviewLines: 70 };
  try {
    fs.appendFileSync(transaction, interceptPublication);
    const late = fail(upgrade, { S11_FAIL_PATH: manifest });
    assert.match(late, /S11 interrupted publication/);
    assert.match(late, /Antigravity local: failed/);
    for (const file of [engine, mcp, hooks, skill, path.join(pluginDir, "LICENSE"), path.join(pluginDir, "assets/stale.svg")]) {
      assert.ok(late.includes(`S11 published ${file}`), late);
    }
    for (const dependency of [engine, mcp]) {
      assert.ok(late.indexOf(`S11 published ${dependency}`) < late.indexOf(`S11 published ${hooks}`), late);
    }
    assert.deepEqual(digests(pluginDir), before, "restore replacements, removals and new files");
    assert.match(execFileSync(engine, ["--version"], { env: isolatedEnv, encoding: "utf8" }), /^agyrs \d+\./);

    const managedHooks = fs.readFileSync(hooks);
    const race = fail(upgrade, { S11_FAIL_PATH: hooks });
    assert.match(race, /changed during sync/);
    assert.match(race, /hooks\.json/);
    assert.equal(fs.readFileSync(hooks, "utf8"), '{"concurrent":true}');
    assert.deepEqual(digests(pluginDir), { ...before, "hooks.json": sha256File(hooks) });
    fs.writeFileSync(hooks, managedHooks);

    const checker = path.join(repoRoot, "scripts/verify-install.mjs");
    const verifier = fs.readFileSync(checker);
    try {
      fs.writeFileSync(checker, 'console.error("S11 rejected install"); process.exit(17);');
      const rejected = fail({ ...both, toolLoading: "eager" });
      assert.match(rejected, /S11 rejected install/);
      assert.match(rejected, /Antigravity local: failed/);
      assert.ok(rejected.includes(`S11 published ${manifest}`), rejected);
      assert.doesNotMatch(rejected, /Codex marketplace: committed/);
      assert.deepEqual(digests(pluginDir), before, "local verification must protect the install manifest too");
      assert.deepEqual(digests(codexDir), oldMarket);
    } finally {
      fs.writeFileSync(checker, verifier);
    }

    // A session started mid-upgrade can pin the new image through rollback.
    const live = fail(upgrade, { S11_FAIL_PATH: manifest, S11_HOLD_NEW_ENGINE: "1" });
    assert.match(live, /S11 MCP holding published image/);
    assert.match(live, /S11 interrupted publication/);
    assert.match(live, /Retained old image/);
    assert.doesNotMatch(live, /Cannot restore/);
    const rolledBack = digests(pluginDir);
    const pending = Object.keys(rolledBack).filter(name => name.startsWith(".agyrs.exe.old.undo-"));
    assert.equal(pending.length, 1);
    assert.equal(rolledBack[pending[0]], sha256File(candidate));
    delete rolledBack[pending[0]];
    assert.deepEqual(rolledBack, before, "locked undo image must not prevent restoring the old engine");

    const split = fail({ ...both, toolLoading: "eager" }, { S11_FAIL_PATH: marketManifest });
    assert.match(split, /S11 interrupted publication/);
    assert.match(split, /Antigravity local: committed/);
    assert.match(split, /Codex marketplace: failed/);
    assert.ok(split.includes(`S11 published ${path.join(marketPackage, "bin/agyrs.exe")}`), split);
    assert.equal(sha256File(engine), sha256File(candidate));
    assert.equal(fs.existsSync(path.join(pluginDir, pending[0])), false, "retry must clean the released image");
    assert.deepEqual(digests(codexDir), oldMarket);
    assert.match(runSync({ ...ag, verify: true }, session), /agyrs install verify PASSED/);
    const committed = digests(pluginDir);

    // Hold the old engine through commit. Even a failed CLI must see a clean package.
    const external = fail(codex, { S11_FAIL_CODEX_ADD: "1", S11_HOLD_OLD_ENGINE: "1" });
    assert.match(external, /S11 MCP holding published image/);
    assert.match(external, /S11 injected plugin add failure/);
    assert.match(external, /Codex marketplace: committed/);
    assert.match(external, /Codex CLI: failed/);
    assert.match(external, /Codex plugin installation failed/);
    assert.equal(fs.readFileSync(versionFile, "utf8"), oldVersion);
    const backups = fs.readdirSync(codexDir).filter(name => /^\.agyrs\.exe\.old\.[0-9a-f]{32}$/.test(name));
    assert.equal(backups.length, 1);
    const marketBackup = path.join(codexDir, backups[0]);
    assert.equal(sha256File(marketBackup), sha256File(previous));
    assert.match(runSync({ ...codex, marketOnly: true, verify: true }, session), /Codex marketplace/);
    assert.equal(fs.existsSync(marketBackup), true, "verification must leave old images alone");
    assert.match(runSync(codex, session), /Codex installation consistency: passed/);
    assert.equal(fs.existsSync(marketBackup), false, "same-image retry must clean released market backups");
    assert.notEqual(fs.readFileSync(versionFile, "utf8"), oldVersion);
    const market = digests(codexDir);
    assert.match(runSync({ ...both, verify: true }, session), /agyrs install verify PASSED/);
    assert.deepEqual(digests(codexDir), market);
    assert.deepEqual(digests(pluginDir), committed);

    // A concurrent writer changes an already-published path before rollback.
    const conflict = fail({ ...ag, binPath: previous, toolLoading: "lazy" }, {
      S11_FAIL_PATH: manifest, S11_EDIT_MCP: "1",
    });
    assert.equal(fs.readFileSync(mcp, "utf8"), '{"concurrent":true}');
    const recovered = digests(pluginDir);
    const backup = Object.keys(recovered).find(key => recovered[key] === committed["mcp_config.json"]);
    assert.ok(backup, "conflicting config requires a usable backup");
    assertConflict(conflict, path.join(pluginDir, backup));
    for (const [name, hash] of Object.entries(committed)) {
      if (name !== "mcp_config.json") assert.equal(recovered[name], hash, name);
    }

    // Restore from the reported backup. If the next backup is modified, keep
    // the newly published configuration in place and preserve the evidence.
    fs.copyFileSync(path.join(pluginDir, backup), mcp);
    const tamper = fail({ ...ag, binPath: previous, toolLoading: "lazy" }, {
      S11_FAIL_PATH: manifest, S11_TAMPER_BACKUP: "1",
    });
    const saved = tamper.match(/^S11 config backup (.+)$/m)?.[1];
    assert.ok(saved, tamper);
    assertConflict(tamper, saved);
    assert.equal(fs.readFileSync(saved, "utf8"), '{"tampered":true}');
    assert.equal(sha256File(mcp), tamper.match(/S11 installed config ([a-f0-9]{64})/)?.[1]);
    assert.equal(sha256File(engine), sha256File(candidate));
  } finally {
    fs.writeFileSync(transaction, original);
  }
}
