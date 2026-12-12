import fs from "node:fs";
import path from "node:path";
import {
  ROOT,
  addError,
  addIssues,
  toPosix,
  readUtf8,
  getRsFile,
  getSrcRsFiles,
} from "./source.mjs";
import { CODE_ENGINE_CRATES } from "./rust.mjs";
import {
  parsePsStringArray,
  assertExactStringSet,
  checkCliOnlyToolsLockstep,
  checkReadOnlyToolsLockstep,
} from "./contracts.mjs";

export function checkReachableExitsAndProvenance(ssot) {
  // 5a. Provenance-providing crates must emit compile-time build metadata, and agyrs-app must embed
  //     the Windows longPathAware application manifest via build.rs.
  const requiredBuildEnvs = [
    "AGYRS_BUILD_GIT_SHA",
    "AGYRS_BUILD_GIT_DIRTY",
    "AGYRS_BUILD_PROFILE",
    "AGYRS_BUILD_TARGET",
  ];
  for (const crateRel of ["crates/agyrs-mcp", "crates/agyrs-shell"]) {
    const crateRoot = path.join(ROOT, crateRel);
    const manifest = readUtf8(path.join(crateRoot, "Cargo.toml"));
    const script = manifest.match(/^build\s*=\s*"([^"]+)"\s*$/m)?.[1] ?? "build.rs";
    const buildRs = path.resolve(crateRoot, script);
    if (!fs.existsSync(buildRs)) {
      addError(
        "BUILD_PROVENANCE_MISSING",
        `${toPosix(buildRs)} is missing`,
        `Add ${toPosix(buildRs)} emitting ${requiredBuildEnvs.join(", ")} for --build-info verification.`
      );
      continue;
    }
    const content = getRsFile(buildRs).raw;
    for (const envKey of requiredBuildEnvs) {
      if (!content.includes(`cargo:rustc-env=${envKey}=`)) {
        addError(
          "BUILD_PROVENANCE_ENV",
          `${toPosix(buildRs)} does not emit ${envKey}`,
          `Emit cargo:rustc-env=${envKey}=... in ${toPosix(buildRs)} so build provenance stays complete.`
        );
      }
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
  const hiddenDiagHintRe =
    /"[^"\n]*\b(?:via|use|call|run)\s+`?(?:doctor|file_locks|port_listeners|diff_impact|dep_graph|affected_tests|symbol_refs|repo_map|pack_context)`?\b[^"\n]*"/i;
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
  const syncPs1Path = path.join(ROOT, "scripts", "sync-plugin.ps1");
  const expectedUnifiedTools = [...ssot.codeTools, ...ssot.defaultUnifiedShellTools];
  const expectedUnifiedEager = [...ssot.codeEager, ...ssot.shellEager];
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

  if (fs.existsSync(syncPs1Path)) {
    const syncRaw = readUtf8(syncPs1Path);
    const toolsMatch = syncRaw.match(/\[string\]\$ShellTools\s*=\s*"([^"]+)"/);
    const eagerMatch = syncRaw.match(/\[string\]\$ShellEagerTools\s*=\s*"([^"]+)"/);
    if (!toolsMatch || !eagerMatch) {
      addError(
        "SYNC_SHELL_TOOLS_PARSE",
        "scripts/sync-plugin.ps1 missing default $ShellTools / $ShellEagerTools parameter",
        "Keep default [string]$ShellTools and [string]$ShellEagerTools literals in scripts/sync-plugin.ps1."
      );
    } else {
      const psShellTools = toolsMatch[1].split(",").map((s) => s.trim()).filter(Boolean);
      const psShellEager = eagerMatch[1]
        .split(",")
        .map((s) => s.trim())
        .filter((s) => s && s.toLowerCase() !== "none");
      assertExactStringSet(
        "SYNC_TOOL_DRIFT",
        "scripts/sync-plugin.ps1 default $ShellTools disagrees with Rust SSOT",
        psShellTools,
        ssot.defaultUnifiedShellTools,
        "Align [string]$ShellTools in scripts/sync-plugin.ps1 with crates/agyrs-app/src/registry.rs DEFAULT_UNIFIED_SHELL_TOOLS."
      );
      assertExactStringSet(
        "SYNC_EAGER_DRIFT",
        "scripts/sync-plugin.ps1 default $ShellEagerTools disagrees with Rust SSOT",
        psShellEager,
        ssot.shellEager,
        "Align [string]$ShellEagerTools in scripts/sync-plugin.ps1 with crates/agyrs-app/src/registry.rs."
      );
    }

    for (const [varName, rule, expectedList, ssotRef] of [
      ["DefaultCodeTools", "SYNC_TOOL_DRIFT", ssot.codeTools, "crates/agyrs-mcp/src/tools.rs TOOL_SPECS"],
      ["DefaultCodeEagerTools", "SYNC_EAGER_DRIFT", ssot.codeEager, "crates/agyrs-app/src/registry.rs"],
      ["DefaultShellEagerTools", "SYNC_EAGER_DRIFT", ssot.shellEager, "crates/agyrs-app/src/registry.rs"],
      ["DefaultShellTools", "SYNC_TOOL_DRIFT", ssot.defaultUnifiedShellTools, "crates/agyrs-app/src/registry.rs DEFAULT_UNIFIED_SHELL_TOOLS"],
      ["ValidShellTools", "SYNC_TOOL_DRIFT", ssot.shellTools, "crates/agyrs-shell/src/shared/tools.rs TOOL_NAMES"],
    ]) {
      const parsed = parsePsStringArray(syncRaw, varName, "scripts/sync-plugin.ps1");
      if (parsed) {
        assertExactStringSet(
          rule,
          `scripts/sync-plugin.ps1 $${varName} disagrees with Rust SSOT`,
          parsed,
          expectedList,
          `Align $${varName} in scripts/sync-plugin.ps1 with ${ssotRef}.`
        );
      }
    }
    const psCliOnly = parsePsStringArray(syncRaw, "CliOnlyTools", "scripts/sync-plugin.ps1");
    if (psCliOnly) addIssues(checkCliOnlyToolsLockstep(ssot.ipcOnlyCodeTools, psCliOnly));
    const psReadOnlyDenied = parsePsStringArray(
      syncRaw,
      "ReadOnlyDeniedTools",
      "scripts/sync-plugin.ps1"
    );
    if (psReadOnlyDenied) {
      addIssues(
        checkReadOnlyToolsLockstep(ssot.codeWriteTools, ssot.shellWriteTools, psReadOnlyDenied)
      );
    }

    if (ssot.pluginInlineBytes !== null) {
      const expectedPreview = String(ssot.pluginInlineBytes);
      const previewAssign = syncRaw.match(/\$envMap\["AGYRS_SHELL_DEFAULT_PREVIEW_BYTES"\]\s*=\s*"(\d+)"/);
      if (!previewAssign || previewAssign[1] !== expectedPreview) {
        addError(
          "SYNC_LIMIT_DRIFT",
          `scripts/sync-plugin.ps1 AGYRS_SHELL_DEFAULT_PREVIEW_BYTES assignment=${previewAssign?.[1] ?? "missing"} (SSOT ${expectedPreview})`,
          `Set $envMap["AGYRS_SHELL_DEFAULT_PREVIEW_BYTES"] = "${expectedPreview}" in scripts/sync-plugin.ps1.`
        );
      }
      for (const [label, re, expectedVal] of [
        ["missing-preview hint", /missing AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=(\d+)/, expectedPreview],
        ["legacy-preview hint", /legacy AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=[^\n]*\(default is now (\d+)\)/, expectedPreview],
        ["legacy-inline hint", /legacy AGYRS_MAX_INLINE_BYTES=[^\n]*\(default is now (\d+)\)/, expectedPreview],
      ]) {
        const hm = syncRaw.match(re);
        if (!hm || hm[1] !== expectedVal) {
          addError(
            "SYNC_LIMIT_DRIFT",
            `scripts/sync-plugin.ps1 ${label} bytes=${hm?.[1] ?? "missing"} (SSOT ${expectedVal})`,
            `Update ${label} in scripts/sync-plugin.ps1 to ${expectedVal}.`
          );
        }
      }
    }

    if (
      !syncRaw.includes('$envMap["AGYRS_SHELL_SCRUB_ENV"] = "1"') ||
      !syncRaw.includes('$envMap["AGYRS_SHELL_SCRUB_ENV"] = "0"')
    ) {
      addError(
        "SYNC_SCRUB_ENV_DRIFT",
        'scripts/sync-plugin.ps1 must support both enabling ("1") and disabling ("0") AGYRS_SHELL_SCRUB_ENV',
        'Keep both AGYRS_SHELL_SCRUB_ENV="1" (-ScrubEnv) and "0" (-ScrubEnv:$false) branches in scripts/sync-plugin.ps1.'
      );
    }
    if (!syncRaw.includes('$envMap["AGYRS_SHELL_REQUIRE_CWD"] = "0"')) {
      addError(
        "SYNC_REQUIRE_CWD_DRIFT",
        'scripts/sync-plugin.ps1 must set AGYRS_SHELL_REQUIRE_CWD="0" by default',
        'Set $envMap["AGYRS_SHELL_REQUIRE_CWD"] = "0" in scripts/sync-plugin.ps1.'
      );
    }
  }
}
