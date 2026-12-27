#!/usr/bin/env node
/**
 * agyrs Turn-0 prefix determinism & token budget gate.
 *
 * Verifies:
 * 1. Rule templates stay under Antigravity's 24,000 B cap and tight Turn-0 budgets.
 * 2. Skill frontmatters stay compact (injected into Turn-0 system prompt across hosts).
 * 3. Two cold MCP handshakes yield byte-identical canonical `tools/list` SHA-256 and zero stderr.
 * 4. Each host's own SessionStart hook emits deterministic subagent context without Git
 *    and a static-first main-session snapshot in the host's native envelope.
 * 5. Combined Turn-0 prefix budget stays strictly bounded.
 */

import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { renderToolRules } from "./antigravity-rules.mjs";
import { buildRegistrationEnv, withWindowsEnvOverrides } from "./child-env.mjs";
import { loadToolManifest } from "./hygiene/manifest.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");

const LIMITS = {
  singleRuleFileBytes: 24_000,
  pluginRuleTemplateBytes: 3_000,
  skillFrontmattersTotalBytes: 1_000,
  eagerToolsSchemaBytes: 14_000,
  snapshotPayloadBytes: 4_000,
  turn0TotalBytes: 22_000,
};

const EXPECTED_SKILLS = ["agyrs-code-intel", "agyrs-edit-shell"];
const PROFILE_NAMES = ["antigravity", "antigravity-code", "codex", "antigravity-read-only", "antigravity-filtered"];

export function budgetProfiles(manifest) {
  const unified = {
    name: "antigravity", host: "antigravity", args: [], rules: "plugin/rules/AGENTS.windows.md",
    enabled: manifest.profiles.all, eager: [...manifest.defaultEager].sort(),
    bodyBaseline: { "agyrs-code-intel": 5652, "agyrs-edit-shell": 7603 },
  };
  const readOnly = unified.enabled.filter(name => !manifest.readOnlyDeniedTools.includes(name));
  const filtered = ["batch_search", "apply_edits", "log_read"];
  return [
    unified,
    {
      name: "antigravity-code", host: "antigravity", args: ["--profile", "code"], rules: "plugin/rules/AGENTS.windows-code.md",
      enabled: manifest.profiles.code, eager: [...manifest.codeEager].sort(),
      bodyBaseline: { "agyrs-code-intel": 5484, "agyrs-edit-shell": 3914 },
    },
    {
      name: "codex", host: "codex", args: ["--tools", manifest.codexDefaultTools.join(",")], rules: null,
      enabled: manifest.codexDefaultTools, eager: [...manifest.codexEager].sort(),
      bodyBaseline: { "agyrs-code-intel": 5948, "agyrs-edit-shell": 8660 },
    },
    {
      ...unified, name: "antigravity-read-only", args: ["--read-only"], readOnly: true,
      enabled: readOnly, eager: unified.eager.filter(name => readOnly.includes(name)),
    },
    {
      ...unified, name: "antigravity-filtered", args: ["--tools", filtered.join(",")],
      enabled: filtered, eager: unified.eager.filter(name => filtered.includes(name)),
    },
  ];
}

function sha256(text) {
  return crypto.createHash("sha256").update(text, "utf8").digest("hex");
}

function approxTokens(bytes) {
  return Math.ceil(bytes / 3.8);
}

function canonicalize(value) {
  if (Array.isArray(value)) {
    return value.map(canonicalize);
  }
  if (value && typeof value === "object") {
    const sorted = {};
    for (const key of Object.keys(value).sort()) {
      sorted[key] = canonicalize(value[key]);
    }
    return sorted;
  }
  return value;
}

function canonicalJson(value) {
  return JSON.stringify(canonicalize(value));
}

function extractFrontmatter(markdown) {
  const m = markdown.match(/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/);
  return m ? m[0] : "";
}

function resolveBinary(explicitBin) {
  if (explicitBin) {
    const abs = path.resolve(ROOT, explicitBin);
    return fs.existsSync(abs) ? abs : null;
  }
  const candidates = [
    path.join(ROOT, "target", "release", "agyrs.exe"),
    path.join(ROOT, "target", "debug", "agyrs.exe"),
  ];
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  return null;
}

function profileEnv(profile) {
  const template = profile.host === "codex" ? "codex/mcp.json" : "plugin/mcp_config.template.json";
  const { env } = JSON.parse(fs.readFileSync(path.join(ROOT, template), "utf8")).mcpServers.agyrs;
  return buildRegistrationEnv({
    AGYRS_TOOL_PROFILE: null,
    AGYRS_TOOLS: null,
    AGYRS_EAGER_TOOLS: null,
    AGYRS_MAX_INLINE_BYTES: null,
    AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: null,
    ...env,
    AGYRS_HOST_PROFILE: profile.host,
  });
}

function coldMcpToolsList(binPath, profile, env) {
  const requests = [
    JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: {
        protocolVersion: "2025-06-18",
        capabilities: {},
        clientInfo: { name: "prefix-budget-gate", version: "1.0.0" },
      },
    }),
    JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized", params: {} }),
    JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} }),
  ].join("\n") + "\n";

  const res = spawnSync(binPath, profile.args, {
    cwd: ROOT,
    input: requests,
    encoding: "utf8",
    timeout: 15_000,
    env,
  });
  if (res.error) {
    throw new Error(`failed to spawn ${binPath}: ${res.error.message}`);
  }
  const stderr = (res.stderr || "").trim();
  const lines = (res.stdout || "")
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);
  let toolsResp = null;
  let instructions;
  for (const line of lines) {
    try {
      const msg = JSON.parse(line);
      if (msg.id === 1) instructions = msg.result?.instructions;
      if (msg.id === 2) toolsResp = msg.result;
    } catch {
      // ignore non-JSON lines if any (will be caught if toolsResp missing)
    }
  }
  if (res.status !== 0 || !instructions?.trim() || !Array.isArray(toolsResp?.tools)) {
    throw new Error(
      `MCP initialize or tools/list failed (exit=${res.status}, stderr=${JSON.stringify(stderr)})`,
    );
  }
  return {
    tools: toolsResp.tools,
    instructions,
    canonical: canonicalJson(toolsResp),
    stderr,
  };
}

function runSessionStart(binPath, host, payloadObj, baseEnv) {
  const env = withWindowsEnvOverrides(baseEnv, {
    AGYRS_STABLE_PREFIX_ONLY: null,
    AGY_SUBAGENT: null,
  });
  const args = host === "codex" ? ["hook-codex", "SessionStart"] : ["session-start"];
  const res = spawnSync(binPath, args, {
    cwd: ROOT,
    input: JSON.stringify(payloadObj),
    encoding: "utf8",
    timeout: 15_000,
    env,
  });
  if (res.error || res.status !== 0) {
    throw new Error(`session-start failed: ${res.error?.message || res.stderr}`);
  }
  const stderr = (res.stderr || "").trim();
  const stdout = (res.stdout || "").trim();
  let parsed;
  try {
    parsed = JSON.parse(stdout);
  } catch (e) {
    throw new Error(`session-start emitted invalid JSON: ${e.message} (raw=${stdout.slice(0, 300)})`);
  }
  let context;
  if (host === "codex") {
    const output = parsed.hookSpecificOutput;
    if (output?.hookEventName !== "SessionStart" || typeof output.additionalContext !== "string") {
      throw new Error("Invalid hook-codex SessionStart response");
    }
    context = output.additionalContext;
  } else {
    context = parsed.injectSteps.map(step => step?.systemMessage?.systemMessage).filter(Boolean).join("\n");
  }
  return { raw: stdout, context, stderr };
}

function measureMcp(binPath, profile, env, failures, observation) {
  const first = coldMcpToolsList(binPath, profile, env);
  const second = coldMcpToolsList(binPath, profile, env);
  const deterministic = first.canonical === second.canonical && first.instructions === second.instructions;
  const cleanStderr = !first.stderr && !second.stderr;
  if (!deterministic) failures.push("MCP instructions or tools/list changed between cold starts");
  if (!cleanStderr) failures.push(`MCP handshake polluted stderr: ${first.stderr || second.stderr}`);
  const toolsListSha256 = sha256(first.canonical);
  const allBytes = first.tools.reduce((sum, tool) => sum + Buffer.byteLength(JSON.stringify(tool)), 0);
  const names = first.tools.map(tool => tool.name).sort();
  if (names.join() !== [...profile.enabled].sort().join()) {
    failures.push(`Expected enabled MCP tools [${profile.enabled}], got [${names}]`);
  }
  // Antigravity gets its eager list from the installer, checked against the manifest in hygiene.
  const antigravity = profile.host === "antigravity";
  if (antigravity && first.tools.some(tool => Object.keys(tool._meta ?? {}).some(key => key.startsWith("anthropic/")))) {
    failures.push("Antigravity tools/list contains unused anthropic metadata");
  }
  const marked = first.tools.filter(tool => antigravity
    ? profile.eager.includes(tool.name)
    : tool._meta?.["anthropic/alwaysLoad"] === true);
  const eagerTools = marked.map(tool => tool.name);
  const eagerBytes = marked.reduce((sum, tool) => sum + Buffer.byteLength(JSON.stringify(tool)), 0);
  if ([...eagerTools].sort().join() !== profile.eager.join()) {
    failures.push(`Expected eager MCP tools [${profile.eager}], got [${eagerTools}]`);
  }
  if (eagerBytes > LIMITS.eagerToolsSchemaBytes) {
    failures.push(`Eager tools schema is ${eagerBytes} B (limit ${LIMITS.eagerToolsSchemaBytes} B)`);
  }
  // A tools/list handshake cannot reveal which schemas the host injected at turn zero.
  if (observation !== undefined) {
    if (observation?.toolsListSha256 !== toolsListSha256 || !Number.isSafeInteger(observation.schemaBytes) ||
        observation.schemaBytes < 0 || typeof observation.source !== "string" || !observation.source.trim()) {
      throw new Error("Invalid host measurement or stale toolsListSha256");
    }
    if (observation.schemaBytes > LIMITS.eagerToolsSchemaBytes) {
      failures.push(`Host loaded ${observation.schemaBytes} B of tool schemas (limit ${LIMITS.eagerToolsSchemaBytes} B)`);
    }
  }
  return {
    bin: path.relative(ROOT, binPath).split(path.sep).join("/"),
    toolCount: first.tools.length, eagerTools, eagerBytes, allBytes,
    instructionsBytes: Buffer.byteLength(first.instructions),
    hostMeasuredBytes: observation?.schemaBytes ?? null, hostSource: observation?.source ?? null,
    toolsListSha256, deterministic, cleanStderr,
  };
}

function measureSkills(binPath, profile, env, failures, warnings) {
  const result = spawnSync(binPath, [...profile.args, "schema", "--skills"], {
    cwd: ROOT, env, encoding: "utf8", timeout: 15_000,
  });
  if (result.error || result.status !== 0 || result.stderr.trim()) {
    throw new Error(`schema --skills failed: ${result.error?.message || result.stderr}`);
  }
  const { skills } = JSON.parse(result.stdout);
  const files = {};
  let frontmatterBytes = 0;
  let bodyBytes = 0;
  for (const name of EXPECTED_SKILLS) {
    const source = fs.readFileSync(path.join(ROOT, "skills", name, "SKILL.md"), "utf8");
    if (skills[name]?.source_sha256 !== sha256(source.replaceAll("\r\n", "\n"))) {
      failures.push(`${name} source differs from embedded skill; rebuild the binary`);
    }
    const text = skills[name]?.text;
    if (!text || text.includes("<!-- agyrs:")) {
      failures.push(`Missing or unrendered skill: ${name}`);
      continue;
    }
    const header = extractFrontmatter(text);
    const headerSize = Buffer.byteLength(header);
    const bodySize = Buffer.byteLength(text) - headerSize;
    if (!header || !text.slice(header.length).trim()) failures.push(`Empty header or body: ${name}`);
    const baseline = profile.bodyBaseline[name];
    if (bodySize > baseline) warnings.push(`${profile.name}: ${name} body grew ${baseline} → ${bodySize} B`);
    files[name] = { frontmatterBytes: headerSize, bodyBytes: bodySize, baselineBytes: baseline };
    frontmatterBytes += headerSize;
    bodyBytes += bodySize;
  }
  if (frontmatterBytes > LIMITS.skillFrontmattersTotalBytes) {
    failures.push(`Rendered skill frontmatters are ${frontmatterBytes} B (limit ${LIMITS.skillFrontmattersTotalBytes} B)`);
  }
  return { files, frontmatterBytes, bodyBytes };
}

function measureSnapshot(binPath, host, env, failures) {
  const main = host === "codex" ? { cwd: ROOT, hook_event_name: "SessionStart" } : { workspacePaths: [ROOT] };
  const stable = { ...main, parent_session_id: "prefix-gate-parent" };
  const first = runSessionStart(binPath, host, stable, env);
  const second = runSessionStart(binPath, host, stable, env);
  const full = runSessionStart(binPath, host, main, env);
  const deterministic = first.raw === second.raw;
  if (!deterministic) failures.push("Non-deterministic subagent SessionStart snapshot");
  const stderr = first.stderr || second.stderr || full.stderr;
  if (stderr) failures.push(`session-start polluted stderr: ${stderr}`);
  const stableText = first.context;
  if (!stableText.includes("Project:") || !stableText.includes("Layout (2 levels):")) {
    failures.push("Subagent SessionStart snapshot missing static Project/Layout sections");
  }
  if (stableText.includes("Git: branch")) failures.push("Subagent SessionStart leaked volatile Git section");
  const stableBytes = Buffer.byteLength(stableText);
  if (stableBytes > LIMITS.snapshotPayloadBytes) {
    failures.push(`SessionStart snapshot text is ${stableBytes} B (limit ${LIMITS.snapshotPayloadBytes} B)`);
  }
  const mainText = full.context;
  const project = mainText.indexOf("Project:");
  const layout = mainText.indexOf("Layout (2 levels):");
  const git = mainText.indexOf("Git: branch");
  const staticBeforeGitOk = project >= 0 && layout > project && (git < 0 || git > layout);
  if (!staticBeforeGitOk) failures.push("Expected Project then Layout before Git in main SessionStart context");
  const hook = host === "codex" ? "hook-codex SessionStart" : "session-start";
  return { hook, stableBytes, stableSha256: sha256(first.raw), deterministic, staticBeforeGitOk };
}

function measureProfile(binPath, profile, failures, warnings, state, observation) {
  const env = withWindowsEnvOverrides(profileEnv(profile), { AGYRS_PLUGIN_DATA: state, AGYRS_IPC_DIR: state });
  const mcp = measureMcp(binPath, profile, env, failures, observation);
  const skills = measureSkills(binPath, profile, env, failures, warnings);
  const sessionStart = measureSnapshot(binPath, profile.host, env, failures);
  const ruleBytes = profile.rules ? Buffer.byteLength(renderToolRules(
    fs.readFileSync(path.join(ROOT, profile.rules), "utf8"), profile.enabled, profile.readOnly,
  )) : 0;
  if (ruleBytes > LIMITS.pluginRuleTemplateBytes) {
    failures.push(`Rendered rules are ${ruleBytes} B (limit ${LIMITS.pluginRuleTemplateBytes} B)`);
  }
  const budgetedSchemaBytes = Math.max(mcp.eagerBytes, mcp.hostMeasuredBytes ?? 0);
  const totalBytes = ruleBytes + skills.frontmatterBytes + budgetedSchemaBytes + mcp.instructionsBytes + sessionStart.stableBytes;
  const turn0Summary = {
    ruleBytes, skillFrontmatterBytes: skills.frontmatterBytes, eagerToolsBytes: mcp.eagerBytes,
    budgetedSchemaBytes, instructionsBytes: mcp.instructionsBytes, stableSnapshotBytes: sessionStart.stableBytes,
    totalBytes, approxTokens: approxTokens(totalBytes), limitBytes: LIMITS.turn0TotalBytes,
  };
  if (totalBytes > LIMITS.turn0TotalBytes) {
    failures.push(`Turn-0 total prefix is ${totalBytes} B (limit ${LIMITS.turn0TotalBytes} B)`);
  }
  return { mcp, skills, sessionStart, turn0Summary };
}

function parseCliArgs(argv) {
  let bin = null;
  let staticOnly = false;
  let jsonOut = false;
  let measurements = {};
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--static-only") {
      staticOnly = true;
    } else if (arg === "--json") {
      jsonOut = true;
    } else if (arg === "--host-measurements" && i + 1 < argv.length) {
      measurements = JSON.parse(fs.readFileSync(argv[++i], "utf8"));
      if (!measurements || typeof measurements !== "object" || Array.isArray(measurements) ||
          Object.keys(measurements).some(name => !PROFILE_NAMES.includes(name))) {
        throw new Error("Expected host measurements keyed by budget profile");
      }
    } else if (arg === "--bin" && i + 1 < argv.length) {
      bin = argv[i + 1];
      i += 1;
    } else if (arg.startsWith("--bin=")) {
      bin = arg.slice("--bin=".length);
    } else if (arg === "-h" || arg === "--help") {
      console.log("Usage: node scripts/prefix-budget.mjs [--bin <path>] [--static-only] [--json] [--host-measurements <file>]");
      console.log("Host measurements: JSON keyed by profile, each with toolsListSha256, schemaBytes and source.");
      process.exit(0);
    } else {
      console.error(`Unknown argument: ${arg}`);
      process.exit(2);
    }
  }
  return { bin, staticOnly, jsonOut, measurements };
}

function main() {
  const args = parseCliArgs(process.argv.slice(2));
  const failures = [];
  const warnings = [];
  const report = {
    rules: {},
    skills: { files: {}, totalBytes: 0 },
    profiles: {},
    mcp: null,
    sessionStart: null,
    turn0Summary: null,
  };

  // 1. Rules budgets
  const rulePaths = [
    "AGENTS.md",
    "plugin/rules/AGENTS.windows.md",
    "plugin/rules/AGENTS.windows-code.md",
  ];
  for (const rel of rulePaths) {
    const abs = path.join(ROOT, rel);
    if (!fs.existsSync(abs)) {
      failures.push(`Missing rule file: ${rel}`);
      continue;
    }
    const bytes = fs.statSync(abs).size;
    report.rules[rel] = { bytes, approxTokens: approxTokens(bytes) };
    if (bytes > LIMITS.singleRuleFileBytes) {
      failures.push(`${rel} is ${bytes} B (exceeds 24,000 B Antigravity truncation cap)`);
    }
    if (rel.startsWith("plugin/rules/") && bytes > LIMITS.pluginRuleTemplateBytes) {
      failures.push(`${rel} is ${bytes} B (exceeds Turn-0 rule template budget ${LIMITS.pluginRuleTemplateBytes} B)`);
    }
  }

  // 2. Skill frontmatters budget
  const skillsDir = path.join(ROOT, "skills");
  if (fs.existsSync(skillsDir)) {
    const entries = fs.readdirSync(skillsDir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name));
    for (const ent of entries) {
      if (!ent.isDirectory()) continue;
      const skillFile = path.join(skillsDir, ent.name, "SKILL.md");
      if (!fs.existsSync(skillFile)) continue;
      const fm = extractFrontmatter(fs.readFileSync(skillFile, "utf8"));
      const bytes = Buffer.byteLength(fm, "utf8");
      if (bytes === 0) {
        failures.push(`skills/${ent.name}/SKILL.md is missing YAML frontmatter`);
      }
      report.skills.files[ent.name] = { bytes, approxTokens: approxTokens(bytes) };
      report.skills.totalBytes += bytes;
    }
  }
  const actualSkills = Object.keys(report.skills.files).sort();
  if (JSON.stringify(actualSkills) !== JSON.stringify(EXPECTED_SKILLS)) {
    failures.push(
      `Expected skill directories [${EXPECTED_SKILLS.join(", ")}], found [${actualSkills.join(", ")}]`,
    );
  }
  report.skills.approxTokens = approxTokens(report.skills.totalBytes);
  if (report.skills.totalBytes > LIMITS.skillFrontmattersTotalBytes) {
    failures.push(
      `Combined skill frontmatters are ${report.skills.totalBytes} B (limit ${LIMITS.skillFrontmattersTotalBytes} B)`,
    );
  }

  // 3 & 4. Dynamic binary checks (dual cold MCP handshake + SessionStart determinism/protocols)
  if (!args.staticOnly) {
    const binPath = resolveBinary(args.bin);
    if (!binPath) {
      failures.push(
        "No compiled agyrs binary found (run `cargo build` or pass `--bin <path>` or `--static-only`)",
      );
    } else {
      for (const profile of budgetProfiles(loadToolManifest(binPath))) {
        const issues = [];
        const state = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-prefix-"));
        try {
          report.profiles[profile.name] = measureProfile(binPath, profile, issues, warnings, state, args.measurements[profile.name]);
        } catch (error) {
          issues.push(error.message);
        } finally {
          fs.rmSync(state, { recursive: true, force: true, maxRetries: 5 });
        }
        failures.push(...issues.map(issue => `${profile.name}: ${issue}`));
      }
      const unified = report.profiles.antigravity;
      if (unified) {
        report.mcp = unified.mcp;
        report.sessionStart = unified.sessionStart;
        report.turn0Summary = unified.turn0Summary;
      }
    }
  }

  if (args.jsonOut) {
    console.log(JSON.stringify({ ok: failures.length === 0, report, failures, warnings }, null, 2));
  } else {
    console.log("agyrs Turn-0 prefix determinism & budget report:");
    for (const [file, info] of Object.entries(report.rules)) {
      console.log(`  Rule  ${file.padEnd(38)} ${String(info.bytes).padStart(6)} B (~${info.approxTokens} tok)`);
    }
    console.log(
      `  Source skill frontmatters (${Object.keys(report.skills.files).length} files)`.padEnd(46) +
        `${String(report.skills.totalBytes).padStart(6)} B (~${report.skills.approxTokens} tok)`,
    );
    for (const [name, { mcp, skills, turn0Summary: summary }] of Object.entries(report.profiles)) {
      console.log(`  ${name}: ${summary.totalBytes} / ${summary.limitBytes} B (~${summary.approxTokens} tok)`);
      const measured = mcp.hostMeasuredBytes === null ? "unmeasured" : `${mcp.hostMeasuredBytes} B (${mcp.hostSource})`;
      console.log(`    All schemas ${mcp.allBytes} B | Plugin marked ${mcp.eagerBytes} B (${mcp.eagerTools.length}/${mcp.toolCount}) | Host measured ${measured}`);
      console.log(`    Rules ${summary.ruleBytes}, rendered headers ${skills.frontmatterBytes}, instructions ${mcp.instructionsBytes}, snapshot ${summary.stableSnapshotBytes} B`);
      const bodies = Object.entries(skills.files).map(([skill, file]) => `${skill} ${file.bodyBytes} B`);
      console.log(`    On demand (excluded): ${bodies.join(", ")}`);
    }
    for (const warning of warnings) console.warn(`  Warning: ${warning}`);
  }

  if (failures.length > 0) {
    console.error("\nPrefix budget gate FAILED:");
    for (const f of failures) {
      console.error(`  - ${f}`);
    }
    process.exit(1);
  }
}

if (process.argv[1] && fs.existsSync(process.argv[1]) &&
    fs.realpathSync.native(process.argv[1]) === fs.realpathSync.native(fileURLToPath(import.meta.url))) {
  main();
}
