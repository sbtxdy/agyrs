import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { buildRegistrationEnv } from "../child-env.mjs";
import {
  ROOT,
  addError,
  toPosix,
  readUtf8,
  getRsFile,
  getSrcRsFiles,
} from "./source.mjs";
import { CODE_ENGINE_CRATES } from "./rust.mjs";
import { assertExactStringSet } from "./contracts.mjs";

// Exercise the installer's actual selection logic without writing a plugin or contacting a host.
function checkSyncTools(ssot, binary) {
  const result = execFileSync("pwsh", ["-NoProfile", "-NonInteractive", "-Command", `
    $ErrorActionPreference = 'Stop'
    $previewDir = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
    . ./scripts/sync-plugin.ps1 -HostTarget Antigravity -PluginDir $previewDir -BinaryPath $env:AGYRS_BIN -DryRun -NoReload -SkipChecks 6>$null
    $names = @($ToolManifest.tools.name) + $ToolManifest.cli_only_tools
    $server = [pscustomobject]@{ args = @('--tools', ($names -join ','), '--read-only') }
    $filtered = Read-ToolSelection $server @() @()
    # Clear template defaults and seed the opposite scrub setting to exercise both overrides.
    function Get-ProbeEnvironment([bool]$ScrubEnv) {
      $ExplicitScrubEnv = $true
      $doc = Get-Content -LiteralPath $SourceMcpTemplate -Raw -Encoding UTF8 | ConvertFrom-Json
      $doc.mcpServers.agyrs.env = [pscustomobject]@{ AGYRS_SHELL_SCRUB_ENV = [string][int](-not $ScrubEnv) }
      $rendered = Render-McpConfigJson -Template $doc | ConvertFrom-Json
      return $rendered.mcpServers.agyrs.env
    }
    $scrubOn = Get-ProbeEnvironment $true
    $scrubOff = Get-ProbeEnvironment $false
    $legacy = [pscustomobject]@{ args = @('--ipc'); env = [pscustomobject]@{
      AGYRS_SHELL_SCRUB_ENV = '0'; AGYRS_MAX_INLINE_BYTES = '16384'
    } }
    $config = [pscustomobject]@{ mcpServers = [pscustomobject]@{ agyrs = $legacy } }
    $hints = @(Get-PreservedMcpUpgradeHints $config $true)
    foreach ($preview in '4096', '16384') {
      $legacy.env = [pscustomobject]@{ AGYRS_SHELL_SCRUB_ENV = '0'; AGYRS_SHELL_DEFAULT_PREVIEW_BYTES = $preview }
      $hints += @(Get-PreservedMcpUpgradeHints $config $true)
    }
    [ordered]@{
      code = $DefaultCodeTools
      codeEager = $DefaultCodeEagerTools
      shell = $DefaultShellTools
      shellEager = $DefaultShellEagerTools
      validShell = $ValidShellTools
      requested = $ShellToolList
      requestedEager = $ShellEagerList
      cliOnly = $CliOnlyTools
      denied = $ReadOnlyDeniedTools
      readOnly = $filtered.Enabled
      enabled = $candidateSelection.Enabled
      eager = $candidateSelection.Eager
      preview = $scrubOff.AGYRS_SHELL_DEFAULT_PREVIEW_BYTES
      requireCwd = $scrubOff.AGYRS_SHELL_REQUIRE_CWD
      scrubOn = $scrubOn.AGYRS_SHELL_SCRUB_ENV
      scrubOff = $scrubOff.AGYRS_SHELL_SCRUB_ENV
      hints = $hints
    } | ConvertTo-Json -Compress
  `], {
    cwd: ROOT, encoding: "utf8", windowsHide: true,
    env: buildRegistrationEnv({ AGYRS_BIN: binary, AGYRS_MAX_INLINE_BYTES: null }),
  });
  const selected = JSON.parse(result);
  for (const [key, expected, rule] of [
    ["code", ssot.codeTools, "SYNC_TOOL_DRIFT"],
    ["codeEager", ssot.codeEager, "SYNC_EAGER_DRIFT"],
    ["shell", ssot.defaultUnifiedShellTools, "SYNC_TOOL_DRIFT"],
    ["shellEager", ssot.shellEager, "SYNC_EAGER_DRIFT"],
    ["validShell", ssot.shellTools, "SYNC_TOOL_DRIFT"],
    ["requested", ssot.defaultUnifiedShellTools, "SYNC_TOOL_DRIFT"],
    ["requestedEager", ssot.shellEager, "SYNC_EAGER_DRIFT"],
    ["cliOnly", ssot.cliOnlyTools, "SYNC_CLI_ONLY_DRIFT"],
    ["denied", ssot.readOnlyDeniedTools, "SYNC_READ_ONLY_DRIFT"],
    ["readOnly", ssot.allTools.filter(name => !ssot.readOnlyDeniedTools.includes(name)), "SYNC_READ_ONLY_DRIFT"],
    ["enabled", ssot.profiles.all, "SYNC_TOOL_DRIFT"],
    ["eager", ssot.defaultEager, "SYNC_EAGER_DRIFT"],
  ]) {
    assertExactStringSet(rule, "scripts/sync-plugin.ps1 " + key, selected[key], expected,
      "Derive installer defaults and permissions from the candidate's schema --manifest.");
  }
  const limit = String(ssot.pluginInlineBytes);
  for (const [key, expected, rule] of [
    ["preview", limit, "SYNC_LIMIT_DRIFT"],
    ["requireCwd", "0", "SYNC_REQUIRE_CWD_DRIFT"],
    ["scrubOn", "1", "SYNC_SCRUB_ENV_DRIFT"],
    ["scrubOff", "0", "SYNC_SCRUB_ENV_DRIFT"],
  ]) {
    if (selected[key] !== expected) {
      addError(rule, `scripts/sync-plugin.ps1 rendered ${key}=${selected[key]}`,
        `Keep the installer setting ${key} at ${expected}.`);
    }
  }
  assertExactStringSet("SYNC_LIMIT_DRIFT", "scripts/sync-plugin.ps1 upgrade hints", selected.hints, [
    `legacy AGYRS_MAX_INLINE_BYTES=16384 (default is now ${limit})`,
    `missing AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=${limit}`,
    ...[4096, 16384].map(old => `legacy AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=${old} (default is now ${limit})`),
  ], "Report the current Antigravity byte limit for preserved legacy configurations.");
}

export function checkReachableExitsAndProvenance(ssot, binary) {
  // 5a. Provenance-providing crates must emit compile-time build metadata, and agyrs-app must embed
  //     the Windows longPathAware application manifest via build.rs.
  const requiredBuildEnvs = [
    "AGYRS_BUILD_GIT_SHA",
    "AGYRS_BUILD_GIT_DIRTY",
    "AGYRS_BUILD_PROFILE",
    "AGYRS_BUILD_TARGET",
  ];
  const buildRoot = path.join(ROOT, "crates", "agyrs-build-info");
  const buildRs = path.join(buildRoot, "build.rs");
  const exports = getRsFile(path.join(buildRoot, "src", "lib.rs")).raw;
  if (!fs.existsSync(buildRs)) {
    addError("BUILD_PROVENANCE_MISSING", toPosix(buildRs) + " is missing",
      "Restore the shared build script emitting " + requiredBuildEnvs.join(", ") + ".");
  } else {
    const content = getRsFile(buildRs).raw;
    for (const envKey of requiredBuildEnvs) {
      if (!content.includes("cargo:rustc-env=" + envKey + "=") || !exports.includes('env!("' + envKey + '")')) {
        addError("BUILD_PROVENANCE_ENV", "agyrs-build-info does not provide " + envKey,
          "Emit the build variable in build.rs and expose it in src/lib.rs for --build-info.");
      }
    }
  }
  for (const crate of ["agyrs-mcp", "agyrs-shell"]) {
    const manifest = readUtf8(path.join(ROOT, "crates", crate, "Cargo.toml"));
    if (!/^agyrs-build-info\.workspace\s*=\s*true\s*$/m.test(manifest)) {
      addError("BUILD_PROVENANCE_MISSING", crate + " is missing agyrs-build-info",
        "Use the shared provenance dependency for --build-info.");
    }
  }
  const appBuildRs = path.join(ROOT, "crates", "agyrs-app", "build.rs");
  const appManifest = path.join(ROOT, "crates", "agyrs-app", "agyrs.exe.manifest");
  if (!fs.existsSync(appBuildRs) || !getRsFile(appBuildRs).raw.includes("agyrs.exe.manifest")) {
    addError(
      "APP_MANIFEST_EMBED_MISSING",
      "crates/agyrs-app/build.rs must embed agyrs.exe.manifest",
      "Keep crates/agyrs-app/build.rs embedding agyrs.exe.manifest into agyrs.exe."
    );
  }
  if (!fs.existsSync(appManifest) || !/<longPathAware\b[^>]*>true<\/longPathAware>/.test(readUtf8(appManifest))) {
    addError(
      "APP_MANIFEST_LONG_PATH",
      "crates/agyrs-app/agyrs.exe.manifest is missing <longPathAware ...>true</longPathAware>",
      "Keep <longPathAware ...>true</longPathAware> in crates/agyrs-app/agyrs.exe.manifest."
    );
  }

  // 5b. Code engine production string literals must never point at CLI-only MCP tools hidden by default.
  const hiddenCliNames = ssot.cliOnlyTools
    .filter(name => !["diagnostics", "semantic_refs", "lsp_status"].includes(name))
    .join("|");
  const hiddenDiagHintRe = new RegExp(
    '"[^"\\n]*\\b(?:via|use|call|run)\\s+\\x60?(?:' + hiddenCliNames + ')\\x60?\\b[^"\\n]*"',
    "i"
  );
  for (const crateName of CODE_ENGINE_CRATES) {
    for (const f of getSrcRsFiles(path.join(ROOT, "crates", crateName, "src"))) {
      if (f.testOnly) continue;
      for (const { lineNo, rawLine } of getRsFile(f.abs).prodEntries) {
        const trimmed = rawLine.trim();
        if (trimmed.startsWith("//")) continue;
        if (hiddenDiagHintRe.test(rawLine)) {
          addError(
            "UNREACHABLE_EXIT_HINT",
            `${f.rel}:${lineNo}: ${trimmed}`,
            "Guide callers to the always-reachable CLI `agyrs <diag> --json` instead of a hidden default MCP diagnostic tool."
          );
        }
      }
    }
  }

  // 5c. Check the installer's actual catalogs, eager routing and limits against the Rust registry.
  const expectedUnifiedTools = ssot.profiles.all;
  const expectedUnifiedEager = ssot.defaultEager;
  const winTplPath = path.join(ROOT, "plugin", "mcp_config.template.json");
  if (fs.existsSync(winTplPath)) {
    const tpl = JSON.parse(readUtf8(winTplPath));
    const agyrsSrv = tpl?.mcpServers?.agyrs ?? {};
    const env = agyrsSrv.env ?? {};
    for (const [rule, key, expectedVal, label] of [
      ["TEMPLATE_LIMIT_DRIFT", "AGYRS_MAX_INLINE_BYTES", ssot.pluginInlineBytes !== null ? String(ssot.pluginInlineBytes) : null, "SSOT"],
      ["TEMPLATE_LIMIT_DRIFT", "AGYRS_SHELL_DEFAULT_PREVIEW_BYTES", ssot.pluginInlineBytes !== null ? String(ssot.pluginInlineBytes) : null, "SSOT"],
      ["TEMPLATE_SCRUB_ENV_DRIFT", "AGYRS_SHELL_SCRUB_ENV", "0", "expected"],
      ["TEMPLATE_REQUIRE_CWD_DRIFT", "AGYRS_SHELL_REQUIRE_CWD", "0", "expected"],
    ]) {
      if (expectedVal !== null && env[key] !== expectedVal) {
        addError(
          rule,
          `plugin/mcp_config.template.json ${key}=${JSON.stringify(env[key])} (${label} ${label === "SSOT" ? expectedVal : JSON.stringify(expectedVal)})`,
          `Set ${key} to "${expectedVal}" in plugin/mcp_config.template.json.`
        );
      }
    }
    const tplTools = Object.keys(agyrsSrv.tools ?? {});
    const unifiedSet = new Set(expectedUnifiedTools);
    for (const name of tplTools) {
      if (!unifiedSet.has(name)) {
        addError(
          "TEMPLATE_UNKNOWN_TOOL",
          `plugin/mcp_config.template.json lists unknown tool \`${name}\` in tools`,
          "Keep plugin/mcp_config.template.json tools keys within default enabled Rust TOOL_SPECS + DEFAULT_UNIFIED_SHELL_TOOLS."
        );
      }
    }
    const tplEager = Object.entries(agyrsSrv.tools ?? {})
      .filter(([, cfg]) => cfg?.eager === true)
      .map(([name]) => name);
    assertExactStringSet(
      "TEMPLATE_EAGER_DRIFT",
      "plugin/mcp_config.template.json eager tools disagree with Rust SSOT",
      tplEager,
      expectedUnifiedEager,
      "Align plugin/mcp_config.template.json tools.*.eager with crates/agyrs-app/src/registry.rs."
    );
  }

  checkSyncTools(ssot, binary);
}
