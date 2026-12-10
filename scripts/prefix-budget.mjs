#!/usr/bin/env node
/**
 * agyrs Turn-0 prefix determinism & token budget gate.
 *
 * Verifies:
 * 1. Rule templates stay under Antigravity's 24,000 B cap and tight Turn-0 budgets.
 * 2. Skill frontmatters stay compact (injected into Turn-0 system prompt across hosts).
 * 3. Two cold MCP handshakes yield byte-identical canonical `tools/list` SHA-256 and zero stderr.
 * 4. Two cold subagent/stable-prefix `session-start` runs yield byte-identical SHA-256 without Git,
 *    and main-session `session-start` payloads emit valid Antigravity `injectSteps` with static-first order.
 * 5. Combined Turn-0 prefix budget stays strictly bounded.
 */

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { withWindowsEnvOverrides } from "./child-env.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");

const LIMITS = {
  singleRuleFileBytes: 24_000,
  pluginRuleTemplateBytes: 3_000,
  skillFrontmattersTotalBytes: 1_000,
  eagerToolsSchemaBytes: 14_000,
  allToolsSchemaBytes: 28_000,
  snapshotPayloadBytes: 4_000,
  turn0TotalBytes: 22_000,
};

const EXPECTED_SKILLS = ["agyrs-code-intel", "agyrs-edit-shell"];
const EXPECTED_DEFAULT_TOOLS = [
  "analyze",
  "apply_edits",
  "batch_search",
  "checkpoint",
  "exec",
  "exec_batch",
  "log_read",
  "quick_outline",
  "read_slices",
  "rename_symbol",
];
const EXPECTED_APP_ONLY_TOOLS = [
  "ui_checkpoint_diff",
  "ui_checkpoint_rollback",
  "ui_checkpoint_timeline",
  "ui_dep_graph",
  "ui_diff_impact",
  "ui_runtime_control",
  "ui_workbench_overview",
];
const EXPECTED_EAGER_TOOLS = [
  "apply_edits",
  "batch_search",
  "exec",
  "quick_outline",
  "read_slices",
];

function isAppOnlyTool(tool) {
  const vis = tool?._meta?.ui?.visibility;
  return Array.isArray(vis) && vis.length === 1 && vis[0] === "app";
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

function coldMcpToolsList(binPath) {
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

  const env = withWindowsEnvOverrides(process.env, {
    AGYRS_HOT_RELOAD: null,
    AGYRS_TOOL_PROFILE: null,
    AGYRS_TOOLS: null,
    AGYRS_EAGER_TOOLS: null,
    AGYRS_MAX_INLINE_BYTES: "9800",
    AGYRS_SESSION_IPC: "0",
  });
  const res = spawnSync(binPath, [], {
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
  for (const line of lines) {
    try {
      const msg = JSON.parse(line);
      if (msg.id === 2) {
        toolsResp = msg.result;
        break;
      }
    } catch {
      // ignore non-JSON lines if any (will be caught if toolsResp missing)
    }
  }
  if (!toolsResp || !Array.isArray(toolsResp.tools)) {
    throw new Error(
      `MCP tools/list failed (exit=${res.status}, stderr=${JSON.stringify(stderr)}, stdout=${JSON.stringify(res.stdout?.slice(0, 400))})`,
    );
  }
  return {
    tools: toolsResp.tools,
    canonical: canonicalJson(toolsResp),
    stderr,
    exitCode: res.status,
  };
}

function runSessionStart(binPath, payloadObj) {
  const env = withWindowsEnvOverrides(process.env, {
    AGYRS_STABLE_PREFIX_ONLY: null,
    AGY_SUBAGENT: null,
  });
  const res = spawnSync(binPath, ["session-start"], {
    cwd: ROOT,
    input: JSON.stringify(payloadObj),
    encoding: "utf8",
    timeout: 15_000,
    env,
  });
  if (res.error) {
    throw new Error(`session-start spawn failed: ${res.error.message}`);
  }
  const stderr = (res.stderr || "").trim();
  const stdout = (res.stdout || "").trim();
  let parsed;
  try {
    parsed = JSON.parse(stdout);
  } catch (e) {
    throw new Error(`session-start emitted invalid JSON: ${e.message} (raw=${stdout.slice(0, 300)})`);
  }
  return { raw: stdout, parsed, stderr, exitCode: res.status };
}

function parseCliArgs(argv) {
  let bin = null;
  let staticOnly = false;
  let jsonOut = false;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--static-only") {
      staticOnly = true;
    } else if (arg === "--json") {
      jsonOut = true;
    } else if (arg === "--bin" && i + 1 < argv.length) {
      bin = argv[i + 1];
      i += 1;
    } else if (arg.startsWith("--bin=")) {
      bin = arg.slice("--bin=".length);
    } else if (arg === "-h" || arg === "--help") {
      console.log("Usage: node scripts/prefix-budget.mjs [--bin <path>] [--static-only] [--json]");
      process.exit(0);
    } else {
      console.error(`Unknown argument: ${arg}`);
      process.exit(2);
    }
  }
  return { bin, staticOnly, jsonOut };
}

function main() {
  const args = parseCliArgs(process.argv.slice(2));
  const failures = [];
  const report = {
    rules: {},
    skills: { files: {}, totalBytes: 0 },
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
      const run1 = coldMcpToolsList(binPath);
      const run2 = coldMcpToolsList(binPath);
      const hash1 = sha256(run1.canonical);
      const hash2 = sha256(run2.canonical);

      if (hash1 !== hash2) {
        failures.push(`Non-deterministic MCP tools/list across cold starts: ${hash1} != ${hash2}`);
      }
      if (run1.stderr || run2.stderr) {
        failures.push(
          `MCP cold handshake polluted stderr (run1=${JSON.stringify(run1.stderr)}, run2=${JSON.stringify(run2.stderr)})`,
        );
      }

      let eagerBytes = 0;
      let allBytes = 0;
      const eagerNames = [];
      const modelTools = run1.tools.filter((t) => !isAppOnlyTool(t));
      const appOnlyTools = run1.tools.filter(isAppOnlyTool);

      for (const tool of modelTools) {
        const serialized = JSON.stringify(tool);
        const bytes = Buffer.byteLength(serialized, "utf8");
        allBytes += bytes;
        if (tool?._meta?.["anthropic/alwaysLoad"] === true) {
          eagerBytes += bytes;
          eagerNames.push(tool.name);
        }
      }
      const actualToolNames = modelTools.map((t) => t.name).sort();
      if (JSON.stringify(actualToolNames) !== JSON.stringify(EXPECTED_DEFAULT_TOOLS)) {
        failures.push(
          `Expected default MCP tools [${EXPECTED_DEFAULT_TOOLS.join(", ")}], got [${actualToolNames.join(", ")}]`,
        );
      }
      const actualAppNames = appOnlyTools.map((t) => t.name).sort();
      if (JSON.stringify(actualAppNames) !== JSON.stringify(EXPECTED_APP_ONLY_TOOLS)) {
        failures.push(
          `Expected app-only UI tools [${EXPECTED_APP_ONLY_TOOLS.join(", ")}], got [${actualAppNames.join(", ")}]`,
        );
      }
      const workbenchTool = appOnlyTools.find((t) => t.name === "ui_workbench_overview");
      const entrypoints = workbenchTool?._meta?.["com.google.antigravity/ui"]?.entrypoints;
      if (!Array.isArray(entrypoints) || entrypoints[0]?.type !== "aux_pane") {
        failures.push("ui_workbench_overview missing com.google.antigravity/ui aux_pane entrypoint");
      }
      for (const inlineTool of ["apply_edits", "analyze"]) {
        const found = modelTools.find((t) => t.name === inlineTool);
        if (found?._meta?.ui?.resourceUri !== "ui://agyrs/inline-card") {
          failures.push(`${inlineTool} missing _meta.ui.resourceUri = ui://agyrs/inline-card`);
        }
      }
      const actualEagerSorted = [...eagerNames].sort();
      if (JSON.stringify(actualEagerSorted) !== JSON.stringify(EXPECTED_EAGER_TOOLS)) {
        failures.push(
          `Expected eager MCP tools [${EXPECTED_EAGER_TOOLS.join(", ")}], got [${actualEagerSorted.join(", ")}]`,
        );
      }
      if (eagerBytes > LIMITS.eagerToolsSchemaBytes) {
        failures.push(`Eager tools schema is ${eagerBytes} B (limit ${LIMITS.eagerToolsSchemaBytes} B)`);
      }
      if (allBytes > LIMITS.allToolsSchemaBytes) {
        failures.push(`All tools schema is ${allBytes} B (limit ${LIMITS.allToolsSchemaBytes} B)`);
      }

      report.mcp = {
        bin: path.relative(ROOT, binPath).split(path.sep).join("/"),
        toolCount: modelTools.length,
        appOnlyCount: appOnlyTools.length,
        eagerTools: eagerNames,
        eagerBytes,
        allBytes,
        toolsListSha256: hash1,
        deterministic: hash1 === hash2,
        cleanStderr: !run1.stderr && !run2.stderr,
      };

      // Dual cold SessionStart (subagent -> stable prefix, byte-identical, no Git)
      const subPayload = { workspacePaths: [ROOT], parent_session_id: "prefix-gate-parent" };
      const ss1 = runSessionStart(binPath, subPayload);
      const ss2 = runSessionStart(binPath, subPayload);
      const ssHash1 = sha256(ss1.raw);
      const ssHash2 = sha256(ss2.raw);
      if (ssHash1 !== ssHash2) {
        failures.push(`Non-deterministic subagent SessionStart snapshot: ${ssHash1} != ${ssHash2}`);
      }
      if (ss1.stderr || ss2.stderr) {
        failures.push(`session-start polluted stderr: ${JSON.stringify(ss1.stderr || ss2.stderr)}`);
      }
      const ssText = ss1.parsed?.injectSteps?.[0]?.systemMessage?.systemMessage || "";
      if (!ssText.includes("Project:") || !ssText.includes("Layout (2 levels):")) {
        failures.push("Subagent SessionStart snapshot missing static Project/Layout sections");
      }
      if (ssText.includes("Git: branch")) {
        failures.push("Subagent SessionStart snapshot leaked volatile Git section");
      }
      const ssBytes = Buffer.byteLength(ssText, "utf8");
      if (ssBytes > LIMITS.snapshotPayloadBytes) {
        failures.push(`SessionStart snapshot text is ${ssBytes} B (limit ${LIMITS.snapshotPayloadBytes} B)`);
      }

      // Main-session Antigravity SessionStart static-before-git ordering check
      const mainSnap = runSessionStart(binPath, { workspacePaths: [ROOT] });
      const mainCtx = mainSnap.parsed?.injectSteps?.[0]?.systemMessage?.systemMessage || "";
      if (!mainCtx) {
        failures.push("Main-session SessionStart payload did not emit injectSteps[0].systemMessage");
      } else {
        const projIdx = mainCtx.indexOf("Project:");
        const layoutIdx = mainCtx.indexOf("Layout (2 levels):");
        const gitIdx = mainCtx.indexOf("Git: branch");
        if (projIdx < 0 || layoutIdx < 0 || projIdx > layoutIdx) {
          failures.push("SessionStart static section ordering broken (expected Project before Layout)");
        }
        if (gitIdx >= 0 && layoutIdx > gitIdx) {
          failures.push("SessionStart emitted volatile Git before static Layout (breaks KV-cache prefix)");
        }
      }

      report.sessionStart = {
        stableBytes: ssBytes,
        stableSha256: ssHash1,
        deterministic: ssHash1 === ssHash2,
        staticBeforeGitOk: Boolean(mainCtx),
      };

      const activeRuleKey = "plugin/rules/AGENTS.windows.md";
      const ruleBytes = report.rules[activeRuleKey]?.bytes || 0;
      const totalTurn0Bytes = ruleBytes + report.skills.totalBytes + eagerBytes + ssBytes;
      report.turn0Summary = {
        ruleBytes,
        skillFrontmatterBytes: report.skills.totalBytes,
        eagerToolsBytes: eagerBytes,
        stableSnapshotBytes: ssBytes,
        totalBytes: totalTurn0Bytes,
        approxTokens: approxTokens(totalTurn0Bytes),
        limitBytes: LIMITS.turn0TotalBytes,
      };
      if (totalTurn0Bytes > LIMITS.turn0TotalBytes) {
        failures.push(
          `Turn-0 total prefix is ${totalTurn0Bytes} B (limit ${LIMITS.turn0TotalBytes} B)`,
        );
      }
    }
  }

  if (args.jsonOut) {
    console.log(JSON.stringify({ ok: failures.length === 0, report, failures }, null, 2));
  } else {
    console.log("agyrs Turn-0 prefix determinism & budget report:");
    for (const [file, info] of Object.entries(report.rules)) {
      console.log(`  Rule  ${file.padEnd(38)} ${String(info.bytes).padStart(6)} B (~${info.approxTokens} tok)`);
    }
    console.log(
      `  Skills frontmatters (${Object.keys(report.skills.files).length} files)`.padEnd(46) +
        `${String(report.skills.totalBytes).padStart(6)} B (~${report.skills.approxTokens} tok)`,
    );
    if (report.mcp) {
      console.log(
        `  MCP   tools/list (${report.mcp.toolCount} model + ${report.mcp.appOnlyCount} app, ${report.mcp.eagerTools.length} eager)`.padEnd(46) +
          `eager ${report.mcp.eagerBytes} B / all ${report.mcp.allBytes} B  sha256=${report.mcp.toolsListSha256.slice(0, 12)}`,
      );
    }
    if (report.sessionStart) {
      console.log(
        `  Hook  SessionStart (stable + main)`.padEnd(46) +
          `${String(report.sessionStart.stableBytes).padStart(6)} B  sha256=${report.sessionStart.stableSha256.slice(0, 12)}`,
      );
    }
    if (report.turn0Summary) {
      const s = report.turn0Summary;
      console.log(
        `  TOTAL Turn-0 static prefix`.padEnd(46) +
          `${String(s.totalBytes).padStart(6)} B (~${s.approxTokens} tok / limit ${s.limitBytes} B)`,
      );
    }
  }

  if (failures.length > 0) {
    console.error("\nPrefix budget gate FAILED:");
    for (const f of failures) {
      console.error(`  - ${f}`);
    }
    process.exit(1);
  }
}

main();
