#!/usr/bin/env node
/**
 * agyrs repository hygiene & architecture guard.
 * Every failure prints: WHAT failed, WHERE it is, and HOW to fix it.
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  ROOT,
  errors,
  clearSourceCaches,
  addError,
  addIssues,
  readUtf8,
  getRsFile,
  getSrcRsFiles,
  getManagedDocFiles,
  walkFiles,
} from "./hygiene/source.mjs";
import { parseWorkspaceMembers, checkCratesAndRustHygiene } from "./hygiene/rust.mjs";
import {
  checkDocsAndManifests,
  checkConfigReference,
  maintenanceWarnings,
  checkMarkdownLinksAndSpecs,
  checkDocDriftAndOrphans,
  checkRetiredUiPreviewWording,
} from "./hygiene/docs.mjs";
import {
  checkWindowsScripts,
  checkUtf8NoBomAndLf,
  checkTestSandboxIsolation,
  checkJsSyntax,
} from "./hygiene/scripts.mjs";
import { loadToolManifest, resolveToolManifestBinary } from "./hygiene/manifest.mjs";
import { budgetProfiles } from "./prefix-budget.mjs";
import {
  checkWorkspaceRootsLockstep,
  checkAnalyzeActionLockstep,
  checkAppBoolEnvLockstep,
  checkIpcAndWriteToolsLockstep,
  checkCodexAndHostProfilesLockstep,
} from "./hygiene/contracts.mjs";
import { checkWorkspaceLibPubExports } from "./hygiene/exports.mjs";
import { checkReachableExitsAndProvenance } from "./hygiene/provenance.mjs";

export { extractProdEntries, getManagedDocFiles } from "./hygiene/source.mjs";
export {
  loadCargoMetadataDeps, checkCrateDependencyBoundaries, findUnreviewedSpawnLoops,
  findProdAllowViolations, findProdExpectViolations, checkWin32LintsLockstep, findProdUnwraps,
} from "./hygiene/rust.mjs";
export { extractCrateTargets } from "./hygiene/cycles.mjs";
export {
  checkRootMarkdownAllowlist, checkForbiddenPlanArchiveDirs, checkOrphanDocsAndSpecs,
  checkDocDriftPatterns, checkEmbeddedHelpAndSchemaDocs, checkRetiredUiPreviewWording,
  checkRetiredShellCliDocs,
} from "./hygiene/docs.mjs";
export {
  checkWorkspaceRootsLockstep, checkAnalyzeActionLockstep, checkAppBoolEnvLockstep,
  checkIpcAndWriteToolsLockstep, checkCodexAndHostProfilesLockstep,
} from "./hygiene/contracts.mjs";
export { findAbsPathTestPathViolations } from "./hygiene/regressions.mjs";
export { checkWorkspaceLibPubExports } from "./hygiene/exports.mjs";

function parseAgyrsBinaryArg(args) {
  let binary = null;
  for (let i = 0; i < args.length; i += 1) {
    const arg = args[i];
    if (arg === "--agyrs-bin") {
      if (!args[i + 1]) throw new Error("--agyrs-bin requires a path");
      binary = args[++i];
    } else if (arg.startsWith("--agyrs-bin=")) {
      binary = arg.slice("--agyrs-bin=".length);
      if (!binary) throw new Error("--agyrs-bin requires a path");
    } else {
      throw new Error("Unknown check-hygiene option: " + arg);
    }
  }
  return binary;
}

async function runCli() {
  clearSourceCaches();
  const rootCargo = readUtf8(path.join(ROOT, "Cargo.toml"));
  const members = parseWorkspaceMembers(rootCargo);
  const managedDocFiles = getManagedDocFiles();
  const binary = resolveToolManifestBinary(parseAgyrsBinaryArg(process.argv.slice(2)));
  const rustSsot = loadToolManifest(binary);
  checkDocsAndManifests(rootCargo);
  const configFile = path.join(ROOT, "docs", "configuration.md");
  const reference = fs.existsSync(configFile) ? readUtf8(configFile) : null;
  if (!reference) addError("HOST_ENV_REFERENCE", "docs/configuration.md is missing or empty", "Restore the host variable reference.");
  function readServer(file) {
    try {
      const server = JSON.parse(readUtf8(path.join(ROOT, file)))?.mcpServers?.agyrs;
      if (!server || typeof server !== "object" || Array.isArray(server)) throw new Error("missing agyrs server");
      if (reference) addIssues(checkConfigReference(file, server, reference));
      return server;
    } catch (error) {
      addError("HOST_MCP_TEMPLATE", file + ": " + error.message, "Provide a valid mcpServers.agyrs object.");
      return null;
    }
  }
  const codexServer = readServer("codex/mcp.json");
  const agyServer = readServer("plugin/mcp_config.template.json");
  const readmes = Object.fromEntries(["README.md", "README.zh-CN.md"].map(file => [file, readUtf8(path.join(ROOT, file))]));
  const forwarded = Array.isArray(codexServer?.env_vars) ? codexServer.env_vars : [];
  for (const warning of maintenanceWarnings(readmes, rustSsot, forwarded)) console.log("[maintenance] " + warning);
  checkMarkdownLinksAndSpecs(managedDocFiles);
  checkCratesAndRustHygiene(members, rootCargo);
  checkWindowsScripts();
  checkTestSandboxIsolation();
  await checkJsSyntax();
  checkUtf8NoBomAndLf();
  checkReachableExitsAndProvenance(rustSsot, binary, agyServer);
  const envFlagsSrc = getRsFile(path.join(ROOT, "crates", "agyrs-core", "src", "env_flags.rs")).raw;
  const boolProdSources = [];
  for (const crateName of members.map((m) => path.basename(m))) {
    for (const f of getSrcRsFiles(path.join(ROOT, "crates", crateName, "src"))) {
      if (f.testOnly) continue;
      boolProdSources.push({ rel: f.rel, text: getRsFile(f.abs).prodRawJoined });
    }
  }
  addIssues(checkAppBoolEnvLockstep(envFlagsSrc, boolProdSources));
  const analyzeRuleEntries = [
    "plugin/rules/AGENTS.windows.md",
    "plugin/rules/AGENTS.windows-code.md",
  ].map((rel) => ({ rel, text: readUtf8(path.join(ROOT, ...rel.split("/"))) }));
  const protocolSrc = getRsFile(
    path.join(ROOT, "crates", "agyrs-mcp", "src", "protocol.rs")
  ).raw;
  const codeToolsSrc = getRsFile(
    path.join(ROOT, "crates", "agyrs-mcp", "src", "tools.rs")
  ).raw;
  const sessionSrc = getRsFile(
    path.join(ROOT, "crates", "agyrs-app", "src", "session.rs")
  ).raw;
  addIssues(checkWorkspaceRootsLockstep(rustSsot, codeToolsSrc, sessionSrc));
  addIssues(checkAnalyzeActionLockstep(rustSsot.analyzeActions, analyzeRuleEntries));
  addIssues(
    checkIpcAndWriteToolsLockstep(
      rustSsot,
      getRsFile(path.join(ROOT, "crates", "agyrs-mcp", "src", "ipc", "connection.rs")).raw,
      getRsFile(path.join(ROOT, "crates", "agyrs-mcp", "src", "ipc", "client.rs")).raw,
      protocolSrc,
      codeToolsSrc,
      [
        {
          tool: "apply_edits",
          rel: "crates/agyrs-mcp/src/cli/apply.rs",
          text: getRsFile(path.join(ROOT, "crates", "agyrs-mcp", "src", "cli", "apply.rs")).raw,
        },
        {
          tool: "rename_symbol",
          rel: "crates/agyrs-mcp/src/cli/rename_symbol.rs",
          text: getRsFile(path.join(ROOT, "crates", "agyrs-mcp", "src", "cli", "rename_symbol.rs")).raw,
        },
        {
          tool: "code_actions",
          rel: "crates/agyrs-mcp/src/cli/semantic.rs",
          text: getRsFile(path.join(ROOT, "crates", "agyrs-mcp", "src", "cli", "semantic.rs")).raw,
        },
      ],
      null,
      getRsFile(path.join(ROOT, "crates", "agyrs-mcp", "src", "protocol", "standalone.rs")).raw
    )
  );
  const skillDirs = fs
    .readdirSync(path.join(ROOT, "skills"), { withFileTypes: true })
    .filter((ent) => ent.isDirectory() && fs.existsSync(path.join(ROOT, "skills", ent.name, "SKILL.md")))
    .map((ent) => ent.name)
    .sort();
  addIssues(
    checkCodexAndHostProfilesLockstep(
      rustSsot,
      {
        pluginJson: readUtf8(path.join(ROOT, "codex", "plugin.json")),
        marketplaceJson: readUtf8(path.join(ROOT, "codex", "marketplace.json")),
        mcpServer: codexServer,
        hooksJson: readUtf8(path.join(ROOT, "codex", "hooks.json")),
      },
      budgetProfiles(rustSsot),
      readUtf8(path.join(ROOT, "scripts", "prefix-budget.mjs")),
      readUtf8(path.join(ROOT, "scripts", "sync-codex.ps1")),
      skillDirs,
      {
        syncPluginSrc: readUtf8(path.join(ROOT, "scripts", "sync-plugin.ps1")),
        verifyInstallSrc: readUtf8(path.join(ROOT, "scripts", "verify-install.mjs")),
        hooksTemplateJson: readUtf8(path.join(ROOT, "plugin", "hooks.template.json")),
      }
    )
  );
  const crateRsFiles = [];
  for (const member of members) {
    const crateName = path.basename(member);
    const crateDir = path.join(ROOT, member);
    for (const rs of walkFiles(crateDir, (_, name) => name.endsWith(".rs"))) {
      const cached = getRsFile(rs);
      crateRsFiles.push({
        crateName,
        rel: cached.rel,
        text: cached.raw,
        get prodEntries() {
          return cached.prodEntries;
        },
        get prodCode() {
          return cached.prodCodeJoined;
        },
      });
    }
  }
  const scriptConsumers = [
    ...walkFiles(path.join(ROOT, "scripts"), (_, name) => /\.(mjs|ps1|py)$/.test(name)),
    ...walkFiles(path.join(ROOT, "tests"), (full, name) => /\.(mjs|ps1|py)$/.test(name) && path.basename(full) !== "hygiene-gates.mjs"),
  ].map((p) => readUtf8(p));
  addIssues(checkWorkspaceLibPubExports(crateRsFiles, scriptConsumers));
  addIssues(checkRetiredUiPreviewWording(crateRsFiles));
  checkDocDriftAndOrphans(managedDocFiles);

  if (errors.length > 0) {
    console.error(`agyrs hygiene check FAILED (${errors.length} issue(s)):\n`);
    for (const err of errors) {
      console.error(err + "\n");
    }
    process.exit(1);
  }

  console.log(
    `agyrs hygiene check PASSED (crates=${members.length}, active_baseline_exemptions=0).`
  );
}

const entryPath = process.argv[1];
if (entryPath && fs.existsSync(entryPath) &&
    fs.realpathSync.native(entryPath) === fs.realpathSync.native(fileURLToPath(import.meta.url))) {
  await runCli();
}
