#!/usr/bin/env node
/**
 * Installed-plugin verification & source-tree reconciliation tool for `agyrs` on Windows.
 *
 * Verifies:
 *   1. `.install-manifest.json` integrity (UTF-8 no BOM, schema v1, plugin identity/version).
 *   2. On-disk managed file fingerprints (CRLF->LF normalized SHA-256 + aggregate `bundle_sha256`).
 *   3. Installed binary raw byte SHA-256, byte length, live `--version` and `--build-info` execution.
 *   4. Optional `--binary-path`: require the installed engine to match the selected file's SHA-256.
 *   5. `mcp_config.json` / `hooks.json` validity & referenced binary existence, plus leftover `.old.*` warnings.
 *   6. Optional `--check-source`: reconciles installed plugin against repo `Cargo.toml`, `plugin/`, `skills/`,
 *      the selected Cargo release build (if present and no explicit file), and current git `HEAD`.
 */

import crypto from "node:crypto";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { buildRegistrationEnv, resolveCargoOutputDir } from "./child-env.mjs";
import { renderToolRules } from "./antigravity-rules.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");

const EXPECTED_SKILL_DIRS = ["agyrs-code-intel", "agyrs-edit-shell"];
const RETIRED_SKILL_DIRS = ["agyrs-recon", "agyrs-atomic-refactor", "agyrs-cli", "agyrs-shell"];
// Keep this offline check independent of the installed binary's self-reported manifest.
const DEFAULT_CODE_TOOLS = [
  "analyze",
  "apply_edits",
  "batch_search",
  "changes",
  "checkpoint",
  "code_actions",
  "inspect",
  "quick_outline",
  "read_slices",
  "rename_symbol",
  "trace",
];
const DEFAULT_UNIFIED_TOOLS = [...DEFAULT_CODE_TOOLS, "verify_delta", "exec", "exec_batch", "log_read"].sort(ordinalCompare);
const LIFECYCLE_HOOKS = [
  ["agyrs-snapshot", "SessionStart", "session-start"],
  ["agyrs-guard", "PreToolUse", "hook-pre-tool", "edit_file|write_file"],
  ["agyrs-invalidate", "PostToolUse", "hook-post-tool", "edit_file|write_file"],
  ["agyrs-notice", "PreInvocation", "hook-pre-invocation"],
];

const NORMALIZED_TEXT_EXTS = new Set([
  ".md",
  ".json",
  ".txt",
  ".toml",
  ".yml",
  ".yaml",
  ".sh",
  ".bash",
  ".ps1",
  ".py",
  ".js",
  ".mjs",
  ".cjs",
  ".ts",
  ".rs",
  ".svg",
]);

function parseArgs(argv) {
  const opts = {
    pluginDir: path.join(os.homedir(), ".gemini", "config", "plugins", "agyrs"),
    syncId: null,
    binaryPath: null,
    mode: "auto",
    checkSource: false,
    strictSource: false,
    json: false,
    help: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--plugin-dir") {
      if (i + 1 >= argv.length || !argv[i + 1]) {
        throw new Error("--plugin-dir requires a non-empty directory path");
      }
      opts.pluginDir = path.resolve(argv[++i]);
    } else if (arg === "--sync-id") {
      if (!/^[0-9a-f]{32}$/.test(argv[i + 1] ?? "")) {
        throw new Error("--sync-id requires the installer's 32-digit hexadecimal transaction ID");
      }
      opts.syncId = argv[++i];
    } else if (arg === "--binary-path") {
      if (!argv[i + 1]?.trim() || argv[i + 1].startsWith("--")) {
        throw new Error("--binary-path requires a file path");
      }
      opts.binaryPath = path.resolve(argv[++i]);
    } else if (arg === "--mode") {
      if (i + 1 >= argv.length || !argv[i + 1]) {
        throw new Error("--mode requires one of: auto, unified, code-only");
      }
      const mode = argv[++i];
      if (!["auto", "unified", "code-only"].includes(mode)) {
        throw new Error(`Invalid --mode '${mode}' (expected auto, unified, or code-only)`);
      }
      opts.mode = mode;
    } else if (arg === "--check-source") {
      opts.checkSource = true;
    } else if (arg === "--strict-source") {
      opts.checkSource = true;
      opts.strictSource = true;
    } else if (arg === "--json") {
      opts.json = true;
    } else if (arg === "-h" || arg === "--help") {
      opts.help = true;
    } else {
      throw new Error(`Unknown option: ${arg}`);
    }
  }
  return opts;
}

function isNormalizedTextFile(filePath) {
  const base = path.basename(filePath);
  if (base === "LICENSE" || base === "README") return true;
  const ext = path.extname(base).toLowerCase();
  return NORMALIZED_TEXT_EXTS.has(ext);
}

function normalizeCrlfBytes(buf) {
  if (!buf.includes(0x0d)) return buf;
  const out = Buffer.allocUnsafe(buf.length);
  let w = 0;
  for (let i = 0; i < buf.length; i += 1) {
    if (buf[i] === 0x0d && i + 1 < buf.length && buf[i + 1] === 0x0a) {
      continue;
    }
    out[w++] = buf[i];
  }
  return out.subarray(0, w);
}

function sha256RawFile(filePath) {
  return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function sha256NormalizedFile(filePath) {
  const raw = fs.readFileSync(filePath);
  const effective = isNormalizedTextFile(filePath) ? normalizeCrlfBytes(raw) : raw;
  return crypto.createHash("sha256").update(effective).digest("hex");
}

function sha256Utf8(text) {
  return crypto.createHash("sha256").update(Buffer.from(text, "utf8")).digest("hex");
}

function ordinalCompare(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

function walkFilesRecursive(dir, baseDir, out) {
  if (!fs.existsSync(dir)) return;
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, ent.name);
    if (ent.isDirectory()) {
      walkFilesRecursive(full, baseDir, out);
    } else if (ent.isFile()) {
      const rel = path.relative(baseDir, full).split(path.sep).join("/");
      out.push({ rel, full });
    }
  }
}

function collectInstalledManagedFiles(pluginDir) {
  const entries = [];
  for (const rel of ["plugin.json", "LICENSE", "rules/AGENTS.md"]) {
    const full = path.join(pluginDir, ...rel.split("/"));
    if (fs.existsSync(full) && fs.statSync(full).isFile()) {
      entries.push({ rel, full });
    }
  }
  for (const sub of ["assets", "skills"]) {
    walkFilesRecursive(path.join(pluginDir, sub), pluginDir, entries);
  }
  entries.sort((a, b) => ordinalCompare(a.rel, b.rel));
  const files = {};
  let bundleInput = "";
  for (const item of entries) {
    const h = sha256NormalizedFile(item.full);
    files[item.rel] = h;
    bundleInput += `${item.rel}  ${h}\n`;
  }
  return { files, bundle_sha256: sha256Utf8(bundleInput) };
}

function collectSourceManagedFiles(repoRoot, registration, skills, errors) {
  const entries = [];
  const addFile = (rel, full) => {
    if (fs.existsSync(full) && fs.statSync(full).isFile()) {
      entries.push({ rel, full });
    }
  };
  addFile("plugin.json", path.join(repoRoot, "plugin", "plugin.json"));
  addFile("LICENSE", path.join(repoRoot, "LICENSE"));
  if (registration) {
    const { tools, readOnly } = registration;
    const codeOnly = tools.every(name => DEFAULT_CODE_TOOLS.includes(name));
    const full = path.join(repoRoot, "plugin", "rules", codeOnly ? "AGENTS.windows-code.md" : "AGENTS.windows.md");
    if (fs.existsSync(full)) {
      const text = renderToolRules(fs.readFileSync(full, "utf8"), tools, readOnly);
      entries.push({ rel: "rules/AGENTS.md", full, text });
    } else {
      errors.push(`Missing source template for rules/AGENTS.md: ${full}`);
    }
  }

  const assetsDir = path.join(repoRoot, "plugin", "assets");
  if (fs.existsSync(assetsDir)) {
    const assetFiles = [];
    walkFilesRecursive(assetsDir, assetsDir, assetFiles);
    for (const f of assetFiles) {
      entries.push({ rel: `assets/${f.rel}`, full: f.full });
    }
  }

  const skillsDir = path.join(repoRoot, "skills");
  if (skills && fs.existsSync(skillsDir)) {
    for (const ent of fs.readdirSync(skillsDir, { withFileTypes: true })) {
      if (!ent.isDirectory()) continue;
      const skill = skills?.[ent.name];
      if (skill) {
        const source = path.join(skillsDir, ent.name, "SKILL.md");
        if (!fs.existsSync(source) || sha256NormalizedFile(source) !== skill.source_sha256) {
          errors.push(`Installed binary embeds different source: skills/${ent.name}/SKILL.md`);
        }
        if (skill.text === null) continue;
      }
      const skillFiles = [];
      walkFilesRecursive(path.join(skillsDir, ent.name), skillsDir, skillFiles);
      for (const f of skillFiles) {
        const text = f.rel === `${ent.name}/SKILL.md` ? skill?.text : undefined;
        entries.push({ rel: `skills/${f.rel}`, full: f.full, text });
      }
    }
  }

  entries.sort((a, b) => ordinalCompare(a.rel, b.rel));
  const files = {};
  let bundleInput = "";
  for (const item of entries) {
    const h = item.text !== undefined ? sha256Utf8(item.text.replaceAll("\r\n", "\n")) : sha256NormalizedFile(item.full);
    files[item.rel] = h;
    bundleInput += `${item.rel}  ${h}\n`;
  }
  return { files, bundle_sha256: sha256Utf8(bundleInput) };
}

function readJsonNoBom(filePath, errors, label) {
  if (!fs.existsSync(filePath)) {
    errors.push(`Missing ${label}: ${filePath}`);
    return null;
  }
  const buf = fs.readFileSync(filePath);
  if (buf.length >= 3 && buf[0] === 0xef && buf[1] === 0xbb && buf[2] === 0xbf) {
    errors.push(`${label} must be UTF-8 without BOM: ${filePath}`);
  }
  try {
    return JSON.parse(buf.toString("utf8"));
  } catch (err) {
    errors.push(`Invalid JSON in ${label} (${filePath}): ${err.message}`);
    return null;
  }
}

function runBinaryCapture(binPath, args, env = buildRegistrationEnv({ AGYRS_HOST_PROFILE: "antigravity" })) {
  try {
    const stdout = execFileSync(binPath, args, {
      encoding: "utf8",
      timeout: 15_000,
      stdio: ["ignore", "pipe", "pipe"],
      env,
    });
    return { ok: true, stdout: stdout.trim(), stderr: "" };
  } catch (err) {
    return {
      ok: false,
      status: err.status ?? null,
      stdout: String(err.stdout || "").trim(),
      stderr: String(err.stderr || "").trim(),
      message: err.message,
    };
  }
}

function normalizeComparePath(p) {
  return path.resolve(p).toLowerCase();
}

function verifyHooks(hooksPath, binary, errors, diagnostics) {
  const before = errors.length;
  const doc = readJsonNoBom(hooksPath, errors, "hooks.json");
  if (errors.length > before) return;
  if (!doc || typeof doc !== "object" || Array.isArray(doc)) {
    errors.push("hooks.json must contain an object with lifecycle hook registrations");
    return;
  }
  const rawDoc = JSON.stringify(doc);
  if (rawDoc.includes("__AGYRS_BIN_CMD__")) {
    errors.push("hooks.json still contains unrendered __AGYRS_BIN_CMD__ placeholder");
  }
  if (rawDoc.includes("__AGYRS_READ_PREVIEW_LINES__")) {
    errors.push("hooks.json still contains unrendered __AGYRS_READ_PREVIEW_LINES__ placeholder");
  }
  const exe = /\s/.test(binary) ? `"${binary}"` : binary;
  for (const [group, event, subcommand, matcher] of LIFECYCLE_HOOKS) {
    const entries = doc[group]?.[event];
    if (!Array.isArray(entries) || !entries.length) {
      diagnostics.push(`hooks.json is missing ${group}.${event}`);
      continue;
    }
    const matching = matcher ? entries.filter((entry) => entry?.matcher === matcher) : entries;
    if (!matching.length) {
      diagnostics.push(`hooks.json ${event} requires matcher '${matcher}'`);
      continue;
    }
    const commands = matcher ? matching.flatMap((entry) => entry.hooks ?? []) : matching;
    if (!commands.some((entry) => entry?.type === "command" && entry.command === `${exe} ${subcommand}`)) {
      diagnostics.push(`hooks.json ${event} must invoke the installed binary with '${subcommand}'`);
    }
  }
  if (Object.hasOwn(doc, "agyrs-read-preview")) {
    const entries = doc["agyrs-read-preview"]?.PostToolUse;
    if (!Array.isArray(entries) || !entries.length) {
      diagnostics.push("hooks.json agyrs-read-preview.PostToolUse must be a non-empty array");
    } else {
      const matching = entries.filter((entry) => entry?.matcher === "^read_file$");
      if (!matching.length) {
        diagnostics.push("hooks.json agyrs-read-preview PostToolUse requires matcher '^read_file$'");
      } else {
        const prefix = `${exe} hook-post-tool --preview-lines `;
        const commands = matching.flatMap((entry) => entry.hooks ?? []);
        const valid = commands.some((entry) => {
          if (entry?.type !== "command" || typeof entry.command !== "string" || !entry.command.startsWith(prefix)) {
            return false;
          }
          const rawLimit = entry.command.slice(prefix.length);
          return /^[1-9]\d*$/.test(rawLimit) && Number.isSafeInteger(Number(rawLimit));
        });
        if (!valid) {
          diagnostics.push(
            "hooks.json agyrs-read-preview PostToolUse must invoke the installed binary with 'hook-post-tool --preview-lines <positive integer>'",
          );
        }
      }
    }
  }
}

// Force the MCP command and issue only initialize/tools-list. A bad registration fails
// verification without accidentally running an arbitrary CLI subcommand.
function verifyToolRegistration(binary, server, errors, serverName = "agyrs") {
  const args = server.args ?? [];
  if (!Array.isArray(args) || args.some((arg) => typeof arg !== "string")) {
    errors.push(`mcpServers.${serverName}.args must be an array of strings`);
    return;
  }
  const flags = (args[0] === "mcp" ? args.slice(1) : args).filter((arg) => arg !== "--ipc");
  let profile = "all";
  let eager;
  let hasExplicitTools = false;
  let readOnly = false;
  for (let i = 0; i < flags.length; i += 1) {
    const arg = flags[i];
    if (arg === "--profile" && i + 1 < flags.length) {
      profile = flags[++i];
    } else if (arg.startsWith("--profile=")) {
      profile = arg.slice("--profile=".length);
    } else if (arg === "--eager-tools" || arg.startsWith("--eager-tools=")) {
      eager = arg === "--eager-tools" ? flags[++i] : arg.slice("--eager-tools=".length);
    } else if (arg === "--tools" || arg.startsWith("--tools=")) {
      hasExplicitTools = true;
      if (arg === "--tools") i += 1;
    } else if (["--workspace", "--read-only-dir", "--writable-dir"].includes(arg)) {
      i += 1;
    } else if (arg === "--read-only") {
      readOnly = true;
    }
  }
  const messages = [
    { jsonrpc: "2.0", id: 1, method: "initialize", params: {
      protocolVersion: "2025-11-25", capabilities: {}, clientInfo: { name: "verify-install", version: "1" },
    } },
    { jsonrpc: "2.0", method: "notifications/initialized" },
    { jsonrpc: "2.0", id: 2, method: "tools/list", params: {} },
  ];
  try {
    const wire = execFileSync(binary, ["mcp", ...flags], {
      cwd: server.cwd,
      input: messages.map((message) => JSON.stringify(message)).join("\n") + "\n",
      env: buildRegistrationEnv({ AGYRS_HOST_PROFILE: "antigravity", ...server.env }),
      encoding: "utf8", timeout: 10_000, windowsHide: true, stdio: ["pipe", "pipe", "pipe"],
    });
    const replies = wire.trim().split(/\r?\n/).map((line) => JSON.parse(line));
    const tools = replies.find((reply) => reply.id === 2)?.result?.tools;
    if (!Array.isArray(tools) || !tools.length) throw new Error("tools/list returned no tools");
    if (!hasExplicitTools && !readOnly) {
      const actualNames = tools.map((entry) => entry.name).sort(ordinalCompare);
      const expectedNames = profile === "code+verify" ? [...DEFAULT_CODE_TOOLS, "verify_delta"]
        : profile === "code" ? DEFAULT_CODE_TOOLS : profile === "all" ? DEFAULT_UNIFIED_TOOLS : null;
      if (expectedNames && JSON.stringify(actualNames) !== JSON.stringify(expectedNames)) {
        throw new Error(`Expected ${expectedNames.length} default ${profile} tools [${expectedNames.join(", ")}], got [${actualNames.join(", ")}]`);
      }
    }
    // Antigravity reads tools.*.eager from the registration, independent of MCP metadata.
    const configured = Object.entries(server.tools ?? {});
    for (const [name] of configured) {
      if (!tools.some(entry => entry.name === name)) throw new Error(`Configured tool '${name}' is missing from tools/list`);
    }
    if (eager != null) {
      const expected = eager.trim().toLowerCase() === "none" ? []
        : [...new Set(eager.split(",").map(name => name.trim()).filter(Boolean))].sort(ordinalCompare);
      const marked = configured.filter(([, settings]) => settings.eager === true).map(([name]) => name).sort(ordinalCompare);
      if (expected.join() !== marked.join()) throw new Error(`Registration eager [${marked}] differs from --eager-tools [${expected}]`);
    }
    // Host visibility affects routing and skills, but cannot turn a shell-capable
    // MCP registration into a code-only one.
    const listed = tools.map((entry) => entry.name);
    const mode = listed.every(name => DEFAULT_CODE_TOOLS.includes(name) || name === "verify_delta")
      ? "code-only" : "unified";
    const visible = listed.filter(name => server.tools?.[name]?.enabled !== false);
    if (!visible.length) throw new Error("No tools remain enabled in mcp_config.json");
    return { tools: visible, readOnly, mode };
  } catch (err) {
    errors.push(`Configured MCP service failed its handshake or tool listing: ${String(err.stderr || err.message).trim()}`);
  }
}

function parseWorkspaceVersion(cargoToml) {
  const sec = cargoToml.match(/\[workspace\.package\]([\s\S]*?)(?:\n\[|$)/);
  if (!sec) return null;
  const vm = sec[1].match(/^\s*version\s*=\s*"([^"]+)"/m);
  return vm ? vm[1] : null;
}

function getRepoGitState(repoRoot) {
  const out = { git_sha: null, git_dirty: null };
  try {
    const sha = execFileSync("git", ["--no-optional-locks", "-C", repoRoot, "rev-parse", "--short=12", "HEAD"], {
      encoding: "utf8",
      timeout: 5_000,
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
    if (sha) out.git_sha = sha;
    const status = execFileSync("git", ["--no-optional-locks", "-C", repoRoot, "status", "--porcelain", "--untracked-files=normal"], {
      encoding: "utf8",
      timeout: 5_000,
      stdio: ["ignore", "pipe", "ignore"],
    });
    out.git_dirty = status.trim().length > 0;
  } catch {
    // Non-git source archive or git unavailable.
  }
  return out;
}

function verifyBinaryEntry({
  key,
  expectedName,
  pluginDir,
  entry,
  expectedVersion,
  errors,
  warnings,
}) {
  if (!entry || typeof entry !== "object") {
    errors.push(`Install manifest missing binaries.${key}`);
    return null;
  }
  const relPath = entry.path;
  if (typeof relPath !== "string" || !relPath) {
    errors.push(`Install manifest binaries.${key}.path is missing`);
    return null;
  }
  const absPath = path.join(pluginDir, ...relPath.split("/"));
  if (!fs.existsSync(absPath) || !fs.statSync(absPath).isFile()) {
    errors.push(`Installed binary missing: ${absPath}`);
    return null;
  }

  const actualBytes = fs.statSync(absPath).size;
  const actualSha = sha256RawFile(absPath);
  if (typeof entry.bytes === "number" && actualBytes !== entry.bytes) {
    errors.push(
      `Binary size mismatch for ${relPath}: disk=${actualBytes}, manifest=${entry.bytes}`,
    );
  }
  if (typeof entry.sha256 === "string" && actualSha !== entry.sha256.toLowerCase()) {
    errors.push(
      `Binary SHA-256 mismatch for ${relPath}: disk=${actualSha.slice(0, 12)}, manifest=${entry.sha256.slice(0, 12)}`,
    );
  }

  const verRes = runBinaryCapture(absPath, ["--version"]);
  if (!verRes.ok) {
    errors.push(`Live smoke failed for ${relPath} --version: ${verRes.stderr || verRes.message}`);
    return { path: relPath, sha256: actualSha, bytes: actualBytes, version: null, build_info: null };
  }
  if (entry.version && verRes.stdout !== entry.version) {
    errors.push(
      `Live --version mismatch for ${relPath}: live='${verRes.stdout}', manifest='${entry.version}'`,
    );
  }
  const verPrefix = `${expectedName} `;
  if (expectedVersion && verRes.stdout !== `${verPrefix}${expectedVersion}`) {
    errors.push(
      `Installed ${relPath} version '${verRes.stdout}' does not match plugin.json version '${expectedVersion}'`,
    );
  }

  let liveBuildInfo = null;
  const biRes = runBinaryCapture(absPath, ["--build-info"]);
  if (biRes.ok && biRes.stdout) {
    try {
      liveBuildInfo = JSON.parse(biRes.stdout);
    } catch (err) {
      errors.push(`Invalid JSON from ${relPath} --build-info: ${err.message}`);
    }
  } else if (entry.build_info) {
    errors.push(
      `Manifest recorded build_info for ${relPath}, but live --build-info failed: ${biRes.stderr || biRes.message}`,
    );
  } else {
    warnings.push(`${relPath} does not support --build-info (legacy prebuilt binary)`);
  }

  if (liveBuildInfo) {
    if (liveBuildInfo.name !== expectedName) {
      errors.push(
        `Live --build-info name mismatch for ${relPath}: got '${liveBuildInfo.name}', expected '${expectedName}'`,
      );
    }
    if (expectedVersion && liveBuildInfo.version !== expectedVersion) {
      errors.push(
        `Live --build-info version mismatch for ${relPath}: got '${liveBuildInfo.version}', expected '${expectedVersion}'`,
      );
    }
    if (entry.build_info) {
      for (const field of ["name", "version", "git_sha", "git_dirty", "profile", "target"]) {
        if (liveBuildInfo[field] !== entry.build_info[field]) {
          errors.push(
            `Live --build-info.${field} mismatch for ${relPath}: live=${JSON.stringify(liveBuildInfo[field])}, manifest=${JSON.stringify(entry.build_info[field])}`,
          );
        }
      }
    }
  }

  return {
    path: relPath,
    sha256: actualSha,
    bytes: actualBytes,
    version: verRes.stdout,
    build_info: liveBuildInfo,
  };
}

// Always compare an explicit file, including when verifying a release ZIP. A source checkout may have no local build.
function compareSelectedBinary(opts, installedSha, errors, warnings) {
  if (!installedSha || (!opts.binaryPath && !opts.checkSource)) return;
  let binary = opts.binaryPath;
  try {
    binary ??= path.join(resolveCargoOutputDir(REPO_ROOT), "release", "agyrs.exe");
    const stat = fs.statSync(binary, { throwIfNoEntry: false });
    if (!stat && !opts.binaryPath) return;
    if (!stat?.isFile()) {
      errors.push(`Expected agyrs binary not found: ${binary}`);
      return;
    }
    const selectedSha = sha256RawFile(binary);
    if (selectedSha !== installedSha) {
      (opts.binaryPath || opts.strictSource ? errors : warnings).push(
        `Binary SHA-256 mismatch against ${binary} (selected=${selectedSha.slice(0, 12)}, installed=${installedSha.slice(0, 12)})`,
      );
    }
  } catch (error) {
    errors.push(`Cannot compare installed agyrs with ${binary ?? "the local Cargo build"}: ${error.message}`);
  }
}

function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`Error: ${err.message}`);
    process.exit(2);
  }

  if (opts.help) {
    console.log(
      [
        "Usage: node scripts/verify-install.mjs [options]",
        "",
        "Options:",
        "  --plugin-dir <DIR>    Installed plugin directory (default: ~/.gemini/config/plugins/agyrs)",
        "  --sync-id <ID>        Installer only. Identify the active transaction's rollback image",
        "  --mode <MODE>         auto (default) | unified | code-only",
        "  --binary-path <FILE>  Require the installed engine to match this file's SHA-256",
        "  --check-source        Compare with this checkout. Without --binary-path, also compare",
        "                        the local release build under CARGO_TARGET_DIR (default: target),",
        "                        including the x86_64-pc-windows-msvc subdirectory when CARGO_BUILD_TARGET is set.",
        "  --strict-source       Run --check-source and fail on git_sha or local build SHA-256 drift",
        "  --json                Output machine-readable JSON report",
        "  -h, --help            Show this help",
      ].join("\n"),
    );
    process.exit(0);
  }

  const errors = [];
  const warnings = [];
  const pluginDir = opts.pluginDir;

  if (!fs.existsSync(pluginDir) || !fs.statSync(pluginDir).isDirectory()) {
    errors.push(`Plugin directory not found: ${pluginDir}`);
  }

  const manifestPath = path.join(pluginDir, ".install-manifest.json");
  const pluginJsonPath = path.join(pluginDir, "plugin.json");
  const manifest = errors.length === 0 ? readJsonNoBom(manifestPath, errors, ".install-manifest.json") : null;
  if (!errors.length && (!manifest || typeof manifest !== "object" || Array.isArray(manifest))) {
    errors.push(".install-manifest.json must contain a JSON object");
  }
  const pluginJson = errors.length === 0 ? readJsonNoBom(pluginJsonPath, errors, "plugin.json") : null;

  let resolvedMode = opts.mode;
  if (manifest) {
    for (const key of ["rules_customized", "rules_skipped"]) {
      if (manifest[key] !== undefined && typeof manifest[key] !== "boolean") {
        errors.push(`Expected boolean ${key} in .install-manifest.json`);
      }
    }
    if (manifest.schema_version !== 1) {
      errors.push(
        `Unsupported .install-manifest.json schema_version: ${JSON.stringify(manifest.schema_version)} (expected 1)`,
      );
    }
    if (manifest.plugin_name !== "agyrs") {
      errors.push(`Unexpected manifest plugin_name: ${JSON.stringify(manifest.plugin_name)}`);
    }
    if (!["code-only", "unified"].includes(manifest.mode)) {
      errors.push("Expected mode 'code-only' or 'unified' in .install-manifest.json");
    } else if (resolvedMode === "auto") {
      resolvedMode = manifest.mode;
    } else if (manifest.mode !== resolvedMode) {
      errors.push(`Install mode mismatch: manifest='${manifest.mode}', requested='${resolvedMode}'`);
    }
  }

  const expectedVersion = pluginJson?.version ?? manifest?.plugin_version ?? null;
  if (pluginJson) {
    if (pluginJson.name !== "agyrs") {
      errors.push(`Installed plugin.json name is '${pluginJson.name}' (expected 'agyrs')`);
    }
    if (manifest?.plugin_version && pluginJson.version !== manifest.plugin_version) {
      errors.push(
        `Version mismatch: plugin.json='${pluginJson.version}' != .install-manifest.json='${manifest.plugin_version}'`,
      );
    }
  }

  // 1. Recompute on-disk normalized managed file fingerprints & bundle_sha256.
  let diskBundle = null;
  if (manifest && fs.existsSync(pluginDir)) {
    diskBundle = collectInstalledManagedFiles(pluginDir);
    const recordedFiles =
      manifest.managed_files && typeof manifest.managed_files === "object"
        ? manifest.managed_files
        : {};
    const allKeys = new Set([...Object.keys(recordedFiles), ...Object.keys(diskBundle.files)]);
    for (const rel of [...allKeys].sort(ordinalCompare)) {
      const rec = recordedFiles[rel];
      const cur = diskBundle.files[rel];
      if (!rec) {
        errors.push(`Untracked managed file added after sync: ${rel}`);
      } else if (typeof rec !== "string" || !/^[0-9a-f]{64}$/.test(rec)) {
        errors.push(`Invalid managed file SHA-256 in .install-manifest.json: ${rel}`);
      } else if (!cur) {
        errors.push(`Managed file missing on disk: ${rel}`);
      } else if (rec !== cur) {
        errors.push(
          `Managed file tampered/modified since sync: ${rel} (disk=${cur.slice(0, 12)}, manifest=${rec.slice(0, 12)})`,
        );
      }
    }
    if (typeof manifest.bundle_sha256 !== "string" || !/^[0-9a-f]{64}$/.test(manifest.bundle_sha256)) {
      errors.push("Manifest missing valid 64-char hex bundle_sha256");
    } else if (diskBundle.bundle_sha256 !== manifest.bundle_sha256) {
      errors.push(
        `bundle_sha256 mismatch: disk=${diskBundle.bundle_sha256.slice(0, 12)}, manifest=${manifest.bundle_sha256.slice(0, 12)}`,
      );
    }
  }

  // 2. Verify installed binaries (byte hash + live --version + live --build-info).
  const liveBinaries = {};
  if (manifest) {
    liveBinaries.agyrs = verifyBinaryEntry({
      key: "agyrs",
      expectedName: "agyrs",
      pluginDir,
      entry: manifest.binaries?.agyrs,
      expectedVersion,
      errors,
      warnings,
    });
    compareSelectedBinary(opts, liveBinaries.agyrs?.sha256, errors, warnings);
    if (Object.keys(manifest.binaries || {}).some((key) => key !== "agyrs")) {
      errors.push("Expected one managed binary, bin/agyrs.exe");
    }
  }

  // 3. Validate mcp_config.json, hooks.json, and check stale .old.* binaries.
  let skills, observed;
  if (fs.existsSync(pluginDir)) {
    const mcpPath = path.join(pluginDir, "mcp_config.json");
    const mcp = readJsonNoBom(mcpPath, errors, "mcp_config.json");
    if (fs.existsSync(mcpPath) && fs.readFileSync(mcpPath, "utf8").includes("__AGYRS_BIN__")) {
      errors.push("mcp_config.json still contains unrendered __AGYRS_BIN__ placeholder");
    }
    const servers = mcp?.mcpServers || {};
    const expectedBin = path.join(pluginDir, "bin", "agyrs.exe");
    const serverName = "agyrs";
    const registration = servers[serverName];
    if (typeof registration?.command !== "string" ||
        normalizeComparePath(registration.command) !== normalizeComparePath(expectedBin) || !fs.existsSync(expectedBin)) {
      errors.push(`mcp_config.json must register mcpServers.${serverName} with the installed binary`);
    } else {
      observed = verifyToolRegistration(expectedBin, registration, errors, serverName);
      if (observed) {
        if (resolvedMode === "auto") resolvedMode = observed.mode;
        if (resolvedMode !== observed.mode) {
          errors.push(`Install mode mismatch: expected '${resolvedMode}', tools/list returned '${observed.mode}'. Check mcp_config.json and resync.`);
        }
        const probe = runBinaryCapture(
          expectedBin,
          ["schema", "--skills", `--tools=${observed.tools.join(",")}`],
          buildRegistrationEnv({ AGYRS_HOST_PROFILE: "antigravity", ...registration.env }),
        );
        try {
          if (!probe.ok) throw new Error(probe.stderr || probe.message);
          skills = JSON.parse(probe.stdout).skills;
          for (const name of EXPECTED_SKILL_DIRS) {
            const { text } = skills[name];
            const rel = `skills/${name}/SKILL.md`;
            if (text === null) {
              if (fs.existsSync(path.join(pluginDir, "skills", name))) errors.push(`Inactive skill installed: ${rel}`);
            } else if (!text || diskBundle?.files[rel] !== sha256Utf8(text.replaceAll("\r\n", "\n"))) {
              errors.push(`Installed skill does not match enabled tools: ${rel}. Run sync-plugin.ps1 without -SkipSkills.`);
            }
          }
        } catch (err) {
          errors.push(`Cannot check profile skills with schema --skills: ${err.message}`);
        }
      }
    }
    if ("shell" in servers || "code" in servers) {
      errors.push("Review mcpServers.code and mcpServers.shell in mcp_config.json. Back up legacy settings outside the plugin, migrate to mcpServers.agyrs and rename any unrelated entries before syncing.");
    }
    if (fs.existsSync(path.join(pluginDir, "bin", "agyrs-shell.exe"))) {
      errors.push("Legacy bin/agyrs-shell.exe is still installed. Close old sessions and move it outside the plugin before syncing.");
    }
    for (const retired of RETIRED_SKILL_DIRS) {
      if (fs.existsSync(path.join(pluginDir, "skills", retired))) {
        errors.push(`Retired skill directory still installed: skills/${retired}`);
      }
    }
    const rulesPath = path.join(pluginDir, "rules", "AGENTS.md");
    if (manifest && diskBundle?.files["rules/AGENTS.md"] && manifest.rules_skipped !== true) {
      const baseline = path.join(pluginDir, ".rules-sha256");
      const recorded = fs.existsSync(baseline)
        ? /^([a-f0-9]{64})[ \t]+AGENTS\.md\r?$/im.exec(fs.readFileSync(baseline, "utf8").replace(/^\uFEFF/, ""))?.[1]
        : undefined;
      const matchesBaseline = recorded?.toLowerCase() === sha256RawFile(rulesPath);
      if (!manifest.rules_customized && !matchesBaseline) {
        errors.push("Missing or mismatched .rules-sha256 for rules/AGENTS.md");
      } else if (manifest.rules_skipped === false && manifest.rules_customized && matchesBaseline) {
        errors.push("rules/AGENTS.md matches its managed baseline but was marked as customized");
      }
    }
    if (fs.existsSync(rulesPath) && /\bagyrs_(code|shell)\b|\bagyrs_(code|shell)_\w/.test(fs.readFileSync(rulesPath, "utf8"))) {
      (manifest?.rules_customized ? warnings : errors).push("Installed tool routing rules use a legacy service prefix");
    }
    const hooksPath = path.join(pluginDir, "hooks.json");
    verifyHooks(hooksPath, expectedBin, errors, manifest?.hooks_customized === true ? warnings : errors);
    const binDir = path.join(pluginDir, "bin");
    if (fs.existsSync(binDir)) {
      // A failed rollback can leave its recovery directory behind after the lock closes.
      const pending = opts.syncId && fs.existsSync(path.join(pluginDir, ".agyrs-sync.lock"))
        && fs.existsSync(path.join(pluginDir, `.agyrs-rollback-${opts.syncId}`))
        ? `agyrs.exe.old.${opts.syncId}` : null;
      const staleOld = fs.readdirSync(binDir).filter((n) => n.includes(".old.") && n !== pending);
      if (staleOld.length > 0) {
        warnings.push(
          `Previous binary backups found in bin/ (${staleOld.join(", ")}). If they remain after sync, close old sessions and sync again.`,
        );
      }
    }
  }

  // 4. Optional reconciliation against repository source tree.
  let sourceSummary = null;
  if (opts.checkSource) {
    const cargoPath = path.join(REPO_ROOT, "Cargo.toml");
    const repoPluginPath = path.join(REPO_ROOT, "plugin", "plugin.json");
    if (!fs.existsSync(cargoPath) || !fs.existsSync(repoPluginPath)) {
      errors.push(`--check-source requires a repository checkout at ${REPO_ROOT}`);
    } else {
      const wsVer = parseWorkspaceVersion(fs.readFileSync(cargoPath, "utf8"));
      const repoPlugin = readJsonNoBom(repoPluginPath, errors, "repo plugin/plugin.json");
      if (wsVer && repoPlugin?.version && wsVer !== repoPlugin.version) {
        errors.push(`Repo version mismatch: Cargo.toml=${wsVer} != plugin/plugin.json=${repoPlugin.version}`);
      }
      if (expectedVersion && wsVer && expectedVersion !== wsVer) {
        errors.push(`Installed version '${expectedVersion}' != repo version '${wsVer}'`);
      }

      const sourceBundle = collectSourceManagedFiles(REPO_ROOT, observed, skills, errors);
      const customRules = manifest?.rules_customized === true;
      if (diskBundle) {
        const allKeys = new Set([
          ...Object.keys(sourceBundle.files),
          ...Object.keys(diskBundle.files),
        ]);
        for (const rel of [...allKeys].sort(ordinalCompare)) {
          // A failed handshake or skill probe already fails verification. Raw templates
          // cannot establish whether a rendered installation has drifted.
          if ((!observed && rel === "rules/AGENTS.md") || (!skills && rel.startsWith("skills/"))) continue;
          if (rel === "rules/AGENTS.md" && (customRules || manifest?.rules_skipped === true)) {
            if (diskBundle.files[rel] !== sourceBundle.files[rel]) {
              warnings.push(customRules
                ? "rules/AGENTS.md carries preserved user customizations (rules_customized=true)"
                : "rules/AGENTS.md was skipped during sync and differs from enabled tools");
            }
            continue;
          }
          const srcH = sourceBundle.files[rel];
          const dstH = diskBundle.files[rel];
          if (!srcH) {
            errors.push(`Installed managed file no longer exists in repo: ${rel}`);
          } else if (!dstH) {
            errors.push(`Repo managed file missing from install: ${rel}`);
          } else if (srcH !== dstH) {
            errors.push(
              `Installed file drifted from repo source: ${rel} (installed=${dstH.slice(0, 12)}, repo=${srcH.slice(0, 12)})`,
            );
          }
        }
      }

      const repoGit = getRepoGitState(REPO_ROOT);
      const codeBi = liveBinaries.agyrs?.build_info;
      const installedSha = codeBi?.git_sha && codeBi.git_sha !== "unknown" ? codeBi.git_sha : null;
      if (repoGit.git_sha && installedSha && installedSha !== repoGit.git_sha) {
        const msg = `Installed binary git_sha (${installedSha}) differs from current repo HEAD (${repoGit.git_sha})`;
        if (opts.strictSource) {
          errors.push(msg);
        } else {
          warnings.push(msg);
        }
      }

      sourceSummary = {
        repo_version: wsVer,
        repo_git_sha: repoGit.git_sha,
        repo_git_dirty: repoGit.git_dirty,
        source_bundle_sha256: observed && skills ? sourceBundle.bundle_sha256 : null,
      };
    }
  }

  const report = {
    ok: errors.length === 0,
    checks: {
      installation_consistency: errors.length ? "failed" : "passed",
      plugin_enabled: "unverified (host enablement unavailable in offline verification)",
      hook_trigger: "unverified (requires a host hook event)",
      transaction_ownership: "unverified (requires a transaction receipt for the workspace and conversation)",
    },
    plugin_dir: pluginDir,
    mode: resolvedMode,
    plugin_version: expectedVersion,
    bundle_sha256: diskBundle?.bundle_sha256 ?? null,
    rules_customized: manifest?.rules_customized ?? false,
    rules_skipped: manifest?.rules_skipped ?? false,
    binaries: liveBinaries,
    source: sourceSummary,
    warnings,
    errors,
  };

  if (opts.json) {
    console.log(JSON.stringify(report, null, 2));
  } else if (report.ok) {
    const codeSha = liveBinaries.agyrs?.build_info?.git_sha ?? "legacy";
    const bundleShort = report.bundle_sha256 ? report.bundle_sha256.slice(0, 12) : "none";
    console.log(
      `agyrs install verify PASSED (mode=${resolvedMode}, version=${expectedVersion}, git=${codeSha}, bundle=${bundleShort}, warnings=${warnings.length}).`,
    );
    for (const w of warnings) {
      console.log(`  WARN: ${w}`);
    }
  } else {
    console.error(`agyrs install verify FAILED (${errors.length} error(s), ${warnings.length} warning(s)):`);
    for (const e of errors) {
      console.error(`  ERROR: ${e}`);
    }
    for (const w of warnings) {
      console.error(`  WARN: ${w}`);
    }
  }

  if (!opts.json) {
    for (const [name, state] of Object.entries(report.checks)) {
      console.log(`Antigravity ${name.replaceAll("_", " ")}: ${state}`);
    }
  }
  process.exit(report.ok ? 0 : 1);
}

main();
