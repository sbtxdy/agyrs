import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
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
  splitFileLines,
  countLines,
  walkFiles,
} from "./source.mjs";
import { parseTomlKeyValues } from "./rust.mjs";
import { checkEnforcedNonGoals } from "./regressions.mjs";

const MAX_AGENTS_LINES = 150;
const MAX_NON_GOALS_LINES = 120;
const MAX_RULE_BYTES = 24_000;

const ALLOWED_ROOT_DOCS = new Set([
  "AGENTS.md",
  "CHANGELOG.md",
  "CONTRIBUTING.md",
  "README.md",
  "README.zh-CN.md",
  "SECURITY.md",
]);
const FORBIDDEN_WORKSPACE_DIRS = ["plans", "archives", "specs/changes"];

// ---------------------------------------------------------------------------
// 1. Root constitution, rule size limits, forbidden shadow docs, version sync
// ---------------------------------------------------------------------------
// The history in the newest reachable release includes all earlier releases.
// A source archive or tagless checkout can still check the published v5.0.0 suffix.
const ARCHIVE_HISTORY = {
  tag: "v5.0.0",
  sha256: "7eef3c84a146489ebeac0c786ab8e6b8457dc55018fd8e1106d23f3974c15073",
};

function historyDigest(text, tag) {
  const normalized = "\n" + text.replaceAll("\r\n", "\n");
  const heading = "\n## [" + tag.slice(1) + "]";
  const offset = normalized.indexOf(heading);
  if (offset < 0) return null;
  // A copied older heading above the protected suffix must not masquerade as a new release.
  const versions = new Set();
  for (const [, version] of normalized.matchAll(/^## \[(\d+\.\d+\.\d+)\]/gm)) {
    if (versions.has(version)) return null;
    if (!versions.has(tag.slice(1)) && version.localeCompare(tag.slice(1), "en", { numeric: true }) < 0) {
      return null;
    }
    versions.add(version);
  }
  return createHash("sha256").update(normalized.slice(offset + 1)).digest("hex");
}

function latestPublishedHistory() {
  if (!fs.existsSync(path.join(ROOT, ".git"))) return ARCHIVE_HISTORY;
  const git = (...args) => execFileSync("git", ["--no-optional-locks", ...args], {
    cwd: ROOT, windowsHide: true, encoding: "utf8", timeout: 10_000,
  });
  const tag = git("tag", "--merged", "HEAD", "--sort=-version:refname", "--list", "v[0-9]*")
    .split(/\r?\n/).find(name => /^v\d+\.\d+\.\d+$/.test(name));
  if (!tag) return ARCHIVE_HISTORY;
  const released = git("cat-file", "blob", "refs/tags/" + tag + ":CHANGELOG.md");
  return { tag, sha256: historyDigest(released, tag) };
}

export function checkPublishedChangelog(text, baseline = latestPublishedHistory()) {
  const { tag, sha256 } = baseline;
  if (sha256 && historyDigest(text, tag) === sha256) return [];
  return [{
    rule: "RELEASED_CHANGELOG",
    location: "CHANGELOG.md history starting at " + tag + " differs from the release",
    fix: "Restore the published sections from " + tag + ":CHANGELOG.md and put new entries under [Unreleased].",
  }];
}

// Review thresholds, not release limits. Host byte budgets and permission tests stay mandatory.
export function maintenanceWarnings(readmes, manifest, forwarded) {
  const warnings = [];
  for (const [file, text] of Object.entries(readmes)) {
    const lines = countLines(text);
    if (lines > 200) warnings.push(`${file}: ${lines} lines. Aim for 150–200 and link detailed references.`);
  }
  for (const [label, count, baseline] of [
    ["MCP tools", manifest.allTools.length, 19],
    ["Codex forwarded AGYRS_* settings", forwarded.filter(key => String(key).startsWith("AGYRS_")).length, 12],
  ]) {
    if (count > baseline) warnings.push(`${label}: ${count} (was ${baseline}). Review reuse and the stabilization rules in specs/NON_GOALS.md.`);
  }
  return warnings;
}

export function checkConfigReference(file, server, reference) {
  const issues = [];
  const seen = new Set();
  if ((Object.hasOwn(server, "env_vars") && !Array.isArray(server.env_vars)) ||
      (Object.hasOwn(server, "env") && (!server.env || typeof server.env !== "object" || Array.isArray(server.env)))) {
    return [{ rule: "HOST_ENV_REFERENCE", location: file, fix: "Use an array for env_vars and an object for env." }];
  }
  // Migration notes mention retired variables. Only configuration table entries are active.
  const table = reference.split(/\r?\n/).filter(line => line.trimStart().startsWith("|")).join("\n");
  const forwarded = server.env_vars ?? [];
  for (const key of [...forwarded, ...Object.keys(server.env ?? {})]) {
    const valid = typeof key === "string" && /^[A-Z][A-Z0-9_]*$/.test(key);
    if (!valid || seen.has(key) || !table.includes("`" + key + "`")) {
      issues.push({
        rule: "HOST_ENV_REFERENCE",
        location: `${file} ${JSON.stringify(key)}: ${!valid ? "invalid name" : seen.has(key) ? "duplicate setting" : "undocumented setting"}`,
        fix: "Assign each variable once per host (env or env_vars) and document it in a settings table in docs/configuration.md.",
      });
    }
    seen.add(key);
  }
  return issues;
}

export function checkDocsAndManifests(rootCargo) {
  const changelog = path.join(ROOT, "CHANGELOG.md");
  addIssues(checkPublishedChangelog(fs.existsSync(changelog) ? readUtf8(changelog) : ""));

  const agentsPath = path.join(ROOT, "AGENTS.md");
  if (!fs.existsSync(agentsPath)) {
    addError(
      "CONSTITUTION",
      "AGENTS.md missing",
      "Create root AGENTS.md (<= 150 lines) with navigation table and core rules."
    );
  } else {
    const text = readUtf8(agentsPath);
    const lineCount = countLines(text);
    const byteSize = Buffer.byteLength(text, "utf8");
    if (lineCount > MAX_AGENTS_LINES) {
      addError(
        "CONSTITUTION_LINES",
        `AGENTS.md has ${lineCount} lines (limit ${MAX_AGENTS_LINES})`,
        "Keep AGENTS.md concise (<= 150 lines) by retaining only irreducible rules and spec links."
      );
    }
    if (byteSize >= MAX_RULE_BYTES) {
      addError(
        "RULE_SIZE_CAP",
        `AGENTS.md is ${byteSize} bytes (limit < ${MAX_RULE_BYTES})`,
        "Trim AGENTS.md below 24,000 bytes to prevent host truncation."
      );
    }
  }

  addIssues(checkRootMarkdownAllowlist(ROOT));

  addIssues(checkForbiddenPlanArchiveDirs(ROOT));

  for (const dirName of ["plugin", "skills"]) {
    for (const md of walkFiles(path.join(ROOT, dirName), (_, name) => name.endsWith(".md"))) {
      const sz = fs.statSync(md).size;
      if (sz >= MAX_RULE_BYTES) {
        addError(
          "RULE_SIZE_CAP",
          `${toPosix(md)} is ${sz} bytes (limit < ${MAX_RULE_BYTES})`,
          "Shorten or split reference details so each rule/skill file stays under 24,000 bytes."
        );
      }
    }
  }

  const version = parseTomlKeyValues(rootCargo, "workspace.package").get("version");
  const wsVersion = version?.match(/^"([^"]+)"$/)?.[1] ?? null;
  const pluginJson = JSON.parse(readUtf8(path.join(ROOT, "plugin", "plugin.json")));
  if (pluginJson.name !== "agyrs") {
    addError(
      "PLUGIN_NAME_LOCK",
      `plugin/plugin.json name is "${pluginJson.name}" (expected "agyrs")`,
      'Keep "name": "agyrs" in plugin/plugin.json.'
    );
  }
  if (!wsVersion || wsVersion !== pluginJson.version) {
    addError(
      "VERSION_LOCKSTEP",
      `Cargo.toml (${wsVersion}) != plugin/plugin.json (${pluginJson.version})`,
      "Update [workspace.package].version in Cargo.toml and version in plugin/plugin.json to match."
    );
  }

  const nonGoalsPath = path.join(ROOT, "specs", "NON_GOALS.md");
  if (!fs.existsSync(nonGoalsPath)) {
    addError(
      "NON_GOALS_MISSING",
      "specs/NON_GOALS.md is missing",
      `Create specs/NON_GOALS.md (<= ${MAX_NON_GOALS_LINES} lines) capturing irreducible non-goals and cross-module invariants.`
    );
  } else {
    const text = readUtf8(nonGoalsPath);
    const lineCount = countLines(text);
    const byteSize = Buffer.byteLength(text, "utf8");
    if (lineCount > MAX_NON_GOALS_LINES) {
      addError(
        "NON_GOALS_LINES",
        `specs/NON_GOALS.md has ${lineCount} lines (limit ${MAX_NON_GOALS_LINES})`,
        `Trim specs/NON_GOALS.md to <= ${MAX_NON_GOALS_LINES} lines; keep prose minimal and let tests/guards enforce code rules.`
      );
    }
    if (byteSize >= MAX_RULE_BYTES) {
      addError(
        "RULE_SIZE_CAP",
        `specs/NON_GOALS.md is ${byteSize} bytes (limit < ${MAX_RULE_BYTES})`,
        "Trim specs/NON_GOALS.md below 24,000 bytes."
      );
    }
  }
}

// ---------------------------------------------------------------------------
// 2. Relative markdown link integrity, HTML media/logo & spec test anchors
// ---------------------------------------------------------------------------
function checkRelativeAssetPath(fromDir, rawUrl, rule, sourceLabel) {
  const clean = rawUrl.split("#")[0].split("?")[0].trim();
  if (!clean || /^(https?:|mailto:|data:)/i.test(clean)) return;
  const target = path.resolve(fromDir, clean);
  if (!fs.existsSync(target)) {
    addError(
      rule,
      `${sourceLabel} -> (${rawUrl})`,
      `Update or remove the broken relative reference in ${sourceLabel}.`
    );
  }
}

export function checkMarkdownLinksAndSpecs(managedDocFiles) {
  for (const md of managedDocFiles) {
    const text = readUtf8(md);
    const rel = toPosix(md);
    const mdDir = path.dirname(md);

    for (const m of text.matchAll(/\[[^\]]+\]\(([^)]+)\)/g)) {
      checkRelativeAssetPath(mdDir, m[1], "BROKEN_LINK", rel);
    }
    for (const m of text.matchAll(/<img\b[^>]*\bsrc\s*=\s*(?:"([^"]+)"|'([^']+)')/gi)) {
      checkRelativeAssetPath(mdDir, m[1] ?? m[2] ?? "", "BROKEN_MEDIA_LINK", rel);
    }
    for (const m of text.matchAll(/<source\b[^>]*\bsrcset\s*=\s*(?:"([^"]+)"|'([^']+)')/gi)) {
      const srcset = m[1] ?? m[2] ?? "";
      for (const candidate of srcset.split(",")) {
        const url = candidate.trim().split(/\s+/)[0];
        if (url) {
          checkRelativeAssetPath(mdDir, url, "BROKEN_MEDIA_LINK", rel);
        }
      }
    }
  }

  const pluginJsonPath = path.join(ROOT, "plugin", "plugin.json");
  if (fs.existsSync(pluginJsonPath)) {
    const pluginJson = JSON.parse(readUtf8(pluginJsonPath));
    const logo = typeof pluginJson.logo === "string" ? pluginJson.logo.trim() : "";
    if (!logo) {
      addError(
        "BROKEN_PLUGIN_LOGO",
        "plugin/plugin.json is missing a non-empty `logo` path",
        'Set "logo" in plugin/plugin.json to a valid relative asset path (e.g. "assets/logo.svg").'
      );
    } else if (!/^(https?:|data:)/i.test(logo)) {
      const logoTarget = path.resolve(path.dirname(pluginJsonPath), logo);
      if (!fs.existsSync(logoTarget) || !fs.statSync(logoTarget).isFile()) {
        addError(
          "BROKEN_PLUGIN_LOGO",
          `plugin/plugin.json logo -> (${logo})`,
          `Ensure ${toPosix(logoTarget)} exists or update "logo" in plugin/plugin.json.`
        );
      }
    }
  }

  checkEnforcedNonGoals();
}

export function checkRootMarkdownAllowlist(rootDir = ROOT) {
  const issues = [];
  if (!fs.existsSync(rootDir)) return issues;
  for (const ent of fs.readdirSync(rootDir, { withFileTypes: true })) {
    if (!ent.isFile() || !/\.md$/i.test(ent.name)) continue;
    if (!ALLOWED_ROOT_DOCS.has(ent.name)) {
      issues.push({
        rule: "SHADOW_DOC",
        location: `Unregistered root Markdown file ${ent.name} exists`,
        fix: "Keep root Markdown limited to AGENTS.md, README*.md, CHANGELOG.md, CONTRIBUTING.md, and SECURITY.md; merge irreducible notes into AGENTS.md or specs/NON_GOALS.md and delete this file.",
      });
    }
  }
  return issues;
}

export function checkForbiddenPlanArchiveDirs(rootDir = ROOT) {
  const issues = [];
  for (const relDir of FORBIDDEN_WORKSPACE_DIRS) {
    const full = path.join(rootDir, ...relDir.split("/"));
    if (fs.existsSync(full)) {
      issues.push({
        rule: "FORBIDDEN_PLAN_ARCHIVE_DIR",
        location: `Forbidden plan/archive directory ${relDir}/ exists`,
        fix: `Keep living plans and archives out of git (git history is the archive); merge irreducible decisions into AGENTS.md or specs/NON_GOALS.md and remove ${relDir}/.`,
      });
    }
  }
  return issues;
}

// ---------------------------------------------------------------------------
// 6. Orphan docs/scripts and stale doc patterns
// ---------------------------------------------------------------------------
export function checkOrphanDocsAndSpecs(rootDir, indexCorpus, agentsText = indexCorpus) {
  const issues = [];
  for (const dirName of ["docs", "specs", "scripts"]) {
    for (const docFile of walkFiles(path.join(rootDir, dirName), (_, n) => n.endsWith(".md"))) {
      const rel = path.relative(rootDir, docFile).split(path.sep).join("/");
      if (dirName === "specs") {
        if (!agentsText.includes(rel)) {
          issues.push({
            rule: "ORPHAN_DOC",
            location: `${rel} is not linked directly from root AGENTS.md`,
            fix: "Link this spec directly from root AGENTS.md with high-trigger routing keywords, or delete it if obsolete.",
          });
        }
      } else if (!indexCorpus.includes(rel)) {
        issues.push({
          rule: "ORPHAN_DOC",
          location: `${rel} is not indexed in root AGENTS.md / README*.md / CONTRIBUTING.md`,
          fix: "Either index this evergreen doc/spec from AGENTS.md (or README.md), or move one-off records to commit/PR notes and delete the file.",
        });
      }
    }
  }
  return issues;
}

export function checkDocDriftAndOrphans(managedDocFiles) {
  const textCache = new Map();
  const readCached = (p) => {
    let text = textCache.get(p);
    if (text === undefined) {
      text = readUtf8(p);
      textCache.set(p, text);
    }
    return text;
  };
  const agentsPath = path.join(ROOT, "AGENTS.md");
  const agentsText = fs.existsSync(agentsPath) ? readCached(agentsPath) : "";
  const indexDocs = ["AGENTS.md", "README.md", "README.zh-CN.md", "CONTRIBUTING.md"]
    .map((rel) => path.join(ROOT, rel))
    .filter((p) => fs.existsSync(p));
  const indexCorpus = indexDocs.map(readCached).join("\n");

  // 6a. Every specs/*.md must be linked directly from AGENTS.md; docs/*.md must be indexed from root docs.
  addIssues(checkOrphanDocsAndSpecs(ROOT, indexCorpus, agentsText));

  // 6b. Every non-test script under scripts/ must be referenced outside itself and its paired test.
  const scriptExts = /\.(?:mjs|ps1|sh|bash|py)$/i;
  const isTestScript = (name) => /\.(?:test|spec)\.[a-z0-9]+$/i.test(name);
  const allScripts = walkFiles(path.join(ROOT, "scripts"), (_, n) => scriptExts.test(n));
  const isGuard = rel => rel === "scripts/check-hygiene.mjs" || rel.startsWith("scripts/hygiene/");

  const refSources = [
    ...managedDocFiles,
    ...walkFiles(path.join(ROOT, ".github", "workflows"), (_, n) => /\.ya?ml$/i.test(n)),
    ...walkFiles(path.join(ROOT, "tests"), (_, n) => /\.(?:m?js|ps1|sh)$/i.test(n)),
    ...allScripts,
  ];
  const refEntries = refSources.map((p) => ({ rel: toPosix(p), text: readCached(p) }));

  for (const scriptFile of allScripts) {
    const base = path.basename(scriptFile);
    if (isTestScript(base)) continue;
    const rel = toPosix(scriptFile);
    const stem = base.replace(scriptExts, "");
    const pairedTestPrefix = `scripts/${stem}.test.`;
    const pairedSpecPrefix = `scripts/${stem}.spec.`;
    const referenced = refEntries.some(
      (src) =>
        src.rel !== rel &&
        (!isGuard(src.rel) || rel.startsWith("scripts/hygiene/")) &&
        !src.rel.startsWith(pairedTestPrefix) &&
        !src.rel.startsWith(pairedSpecPrefix) &&
        src.text.includes(base)
    );
    if (!referenced) {
      addError(
        "ORPHAN_SCRIPT",
        `${rel} is not referenced by any doc, workflow, test suite, or other script`,
        "Document and wire this script into docs/CI, or delete it (along with any paired test) if deprecated."
      );
    }
  }

  // 6c. Ratchet stale command/path patterns out of evergreen docs, SVGs, templates, scripts & issue templates.
  const staleDocTargets = [
    ...managedDocFiles.filter((p) => toPosix(p) !== "CHANGELOG.md"),
    ...walkFiles(path.join(ROOT, "docs", "assets"), (_, n) => /\.svg$/i.test(n)),
    ...walkFiles(path.join(ROOT, "plugin"), (_, n) => /\.json$/i.test(n)),
    ...walkFiles(path.join(ROOT, "codex"), (_, n) => /\.(?:json|md)$/i.test(n)),
    ...allScripts.filter((p) => !isGuard(toPosix(p))),
    ...walkFiles(path.join(ROOT, ".github", "ISSUE_TEMPLATE"), (_, n) => /\.ya?ml$/i.test(n)),
  ];

  for (const targetFile of staleDocTargets) {
    addIssues(checkDocDriftPatterns(toPosix(targetFile), readCached(targetFile)));
  }

  // 6d. Ratchet stale wording and formatting slips in embedded CLI help, MCP schema, and crate metadata.
  const helpPath = path.join(ROOT, "crates", "agyrs-mcp", "src", "cli", "help.rs");
  const toolsPath = path.join(ROOT, "crates", "agyrs-mcp", "src", "tools.rs");
  const outlineCargoPath = path.join(ROOT, "crates", "agyrs-outline", "Cargo.toml");
  if (fs.existsSync(helpPath) && fs.existsSync(toolsPath) && fs.existsSync(outlineCargoPath)) {
    addIssues(
      checkEmbeddedHelpAndSchemaDocs(
        getRsFile(helpPath).raw,
        getRsFile(toolsPath).raw,
        readUtf8(outlineCargoPath)
      )
    );
  }

  for (const rel of ["crates/agyrs-mcp/templates/root.txt", "crates/agyrs-mcp/templates/mcp.txt"]) {
    addIssues(checkEmbeddedHelp(readUtf8(path.join(ROOT, rel)), rel));
  }

  const shellDocEntries = [];
  const shellCargoPath = path.join(ROOT, "crates", "agyrs-shell", "Cargo.toml");
  if (fs.existsSync(shellCargoPath)) {
    shellDocEntries.push({ rel: "crates/agyrs-shell/Cargo.toml", text: readUtf8(shellCargoPath) });
  }
  const shellArchPath = path.join(ROOT, "crates", "agyrs-shell", "tests", "architecture.rs");
  if (fs.existsSync(shellArchPath)) {
    shellDocEntries.push({ rel: "crates/agyrs-shell/tests/architecture.rs", text: getRsFile(shellArchPath).raw });
  }
  const shellSrcDir = path.join(ROOT, "crates", "agyrs-shell", "src");
  for (const f of getSrcRsFiles(shellSrcDir)) {
    if (f.testOnly) continue;
    shellDocEntries.push({ rel: f.rel, text: getRsFile(f.abs).raw });
  }
  addIssues(checkRetiredShellCliDocs(shellDocEntries));
}

const STALE_DOC_PATTERNS = [
  {
    // Retired supervisor settings and commands must not reappear as active
    // configuration examples. Migration notes in the contract, changelog and
    // configuration reference are intentionally allowed to mention them.
    re: /\bAGYRS_HOT_RELOAD\s*=\s*[01]\b|`(?:agyrs(?:\.exe)?\s+reload(?:\s+[^`]*)?)`/i,
    exclude: new Set(["specs/REFACTOR_V6.md", "CHANGELOG.md", "docs/configuration.md", "plugin/README.md"]),
    fix: "Remove retired hot-reload configuration and `agyrs reload` examples. Start a new session after plugin sync finishes to load the replacement binary.",
  },
  {
    re: /Manage jobs[^\n]*`job_write`|在同一连接上管理作业[^\n]*`job_write`/i,
    exclude: new Set(["specs/REFACTOR_V6.md", "CHANGELOG.md", "docs/configuration.md"]),
    fix: "Remove `job_write` from active tool lists. Use `job_start`, `job_wait`, `job_list`, `job_kill` and `log_read`.",
  },
  {
    re: /\b`?dep_graph`? maps imports,\s*`?repo_map`? ranks files\b/i,
    exclude: new Set(["specs/REFACTOR_V6.md", "CHANGELOG.md"]),
    fix: "Remove the retired `repo_map` action from active skill guidance. Use `task_context`, `dep_graph`, `quick_outline` and `pack_context`.",
  },
  {
    re: /\bXDG_STATE_HOME\b|\bcross-platform code engine\b|跨平台代码引擎/i,
    fix: "agyrs is Windows-only. Document private storage under AGYRS_PLUGIN_DATA, PLUGIN_DATA or %LOCALAPPDATA%\\agyrs\\data.",
  },
  {
    re: /\bExcludes AST rewrites\b|\bAST rewrites? (?:cannot|can't) be formatted\b/i,
    fix: "AST rewrites support format with execution permission. Use preview_format for a formatted dry run.",
  },
  {
    re: /\bcargo\s+test\s+--test\s+(?:architecture|contract_snapshot)\b/,
    fix: "Pass `-p agyrs-shell` (e.g. `cargo test -p agyrs-shell --test architecture`) so the command works from workspace root.",
  },
  {
    re: /\bcargo\s+test(?:\s+-p\s+agyrs-shell)?\s+win32::/,
    fix: "Win32 FFI unit tests live in `agyrs-win32`; use `cargo test -p agyrs-win32`.",
  },
  {
    re: /Windows Shell MCP server \(agyrs-shell\)/,
    fix: "Windows uses the unified `agyrs` MCP service (`Unified Windows MCP server (agyrs)`).",
  },
  {
    re: /(?<![A-Za-z0-9_/-])`src\/win32\/`/,
    fix: "Win32 FFI lives in `crates/agyrs-win32/src/win32/`, not `src/win32/`.",
  },
  {
    re: /diagnostics.*re-enabled on MCP/i,
    fix: "Windows host diagnostics (`agyrs doctor`, `port-listeners`, `file-locks`) are CLI-only. Use `analyze` for source diagnostics and `agyrs schema --manifest` for the shell tool list.",
  },
  {
    re: /\b(?:agyrs-code(?!-intel)|AGENTS\.unix\.md|mcp_config\.unix\.template\.json|install-plugin\.sh|check\.sh|Claude Code)\b|Unix pipe(?:line)?s|agyrs-shell:\/\/logs\//i,
    fix: "Remove references to retired Unix/macOS cross-platform artifacts (`agyrs-code`, `AGENTS.unix.md`, `install-plugin.sh`, `check.sh`, `Unix pipelines`), retired Claude Code hooks, and removed `agyrs-shell://logs/` resource templates.",
  },
  {
    // The Codex SessionStart probe reads this field from its native hook response.
    re: /\bhookSpecificOutput\b/i,
    exclude: new Set(["scripts/prefix-budget.mjs"]),
    fix: "Use Antigravity injectSteps for Antigravity hooks. Only Codex probes consume hookSpecificOutput.",
  },
  {
    re: /(?:skills\/agyrs-(?:recon|atomic-refactor|cli|shell)|skill:\/\/agyrs-(?:recon|atomic-refactor|cli|shell)|\bagyrs-(?:recon|atomic-refactor|cli|shell)-guide)\b/i,
    fix: "Replace retired skill path/URI/guide references (`agyrs-recon`, `agyrs-atomic-refactor`, `agyrs-cli`, `agyrs-shell`) with `agyrs-code-intel` / `agyrs-edit-shell`.",
  },
  {
    re: /\bagyrs-(?:recon|atomic-refactor|cli)\b/i,
    exclude: new Set(["scripts/sync-plugin.ps1", "scripts/verify-install.mjs"]),
    fix: "Replace retired skill names (`agyrs-recon`, `agyrs-atomic-refactor`, `agyrs-cli`) with `agyrs-code-intel` / `agyrs-edit-shell`.",
  },
  {
    re: /\b(?:wsl[-_]doctor|WSL\s*2)\b|--check-wsl\b/i,
    fix: "WSL 2 runtime and `wsl-doctor` were removed; describe only the 3 Windows runtimes (Git Bash, PowerShell 7, Python) and 3 CLI diagnostics (`doctor`, `port-listeners`, `file-locks`).",
  },
  {
    re: /`(?:port_listeners|file_locks)`/,
    only: new Set(["README.md", "README.zh-CN.md"]),
    fix: "Use CLI hyphenated diagnostic subcommand names (`agyrs doctor`, `port-listeners`, `file-locks`) in README tool tables instead of legacy underscore MCP names.",
  },
  {
    re: /\b(?:syntaxCheck|expectedRev|output_encoding|case_insensitive|timeoutSec|maxChars|wordBoundary|outputMode|caseSensitive|dryRun|bestEffort|showDiff|rollbackOnVerifyFail|verifyTimeoutMs|maxVerifyChars|renameTo|endTarget|exportedOnly|withTests|withCallers|detectCycles|verifyCompact|tailLines|filterRegex)\b|\bverify\.cwd\b/,
    fix: "Use current snake_case parameters (`syntax_check`, `expected_rev`, `encoding`, `case_sensitive`, `verify_cwd`, `timeout_ms`, etc.).",
  },
  {
    re: /\b3\s+(?:Eager|常驻)\s*\+\s*9\s+(?:Lazy|懒加载)\b/i,
    exclude: new Set(["README.md", "README.zh-CN.md"]),
    fix: "Use the profile defaults and host-specific eager sets from `agyrs schema --manifest`.",
  },
  {
    re: /\b5\s+(?:Eager|常驻)\s*\+\s*5\s+(?:Lazy|懒加载)|\b10\s+Default\b|默认\s*10\s*工具/i,
    fix: "Check the default tool count and eager split with `agyrs schema --manifest`.",
  },
  {
    re: /\bAll\s+12\s+MCP\s+tools\b/i,
    only: new Set(["SECURITY.md"]),
    fix: "Check the full catalog and default profile separately in `agyrs schema --manifest`.",
  },
  {
    re: /\bIn-memory\s+caches\s+only\b/i,
    only: new Set(["SECURITY.md"]),
    fix: "Document private external PLUGIN_DATA persistence (index-cache, checkpoints, spill files, hook-state) instead of claiming in-memory only.",
  },
  {
    re: /enable\s+`?AGYRS_SHELL_SCRUB_ENV=1`?\s+by\s+default/i,
    only: new Set(["SECURITY.md"]),
    fix: "Antigravity defaults to AGYRS_SHELL_SCRUB_ENV=0 (opt-in via -ScrubEnv); Codex sets it to 1.",
  },
  {
    re: /\bagyrs\s+read\b[^\n]*(?:--start\b|--end\b|--symbol\b)/,
    fix: "Use slice locators (`agyrs read <FILE>:N-M` or `<FILE>::<SYMBOL>`); `--start`/`--end`/`--symbol` do not exist.",
  },
  {
    re: /\bstream:\s*"stdout"\s*\|\s*"stderr"\s*\|\s*"combined"/,
    fix: '`log_read` stream enum is `"stdout" | "stderr" | "both"`, not `"combined"`.',
  },
  {
    re: /# rev:<12hex>/,
    fix: "`read_slices` emits `[rev:<12hex>, <N>L]` headers, not `# rev:<12hex>`.",
  },
  {
    re: /\(`action`\s*\+\s*`target`(?:\s*\/\s*options)?\)/,
    fix: "`analyze` uses `paths`/`symbol`/`focus` (strict closed schema with no `target` parameter).",
  },
  {
    re: /\binline\s+UI\s+preview\b/i,
    fix: "Remove retired MCP Apps UI preview wording (use `unified diff preview` instead).",
  },
];

export function checkDocDriftPatterns(rel, text) {
  const issues = [];
  const lines = splitFileLines(text);
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    for (const rule of STALE_DOC_PATTERNS) {
      if (rule.exclude?.has(rel)) continue;
      if (rule.only && !rule.only.has(rel)) continue;
      if (rule.re.test(line)) {
        issues.push({
          rule: "STALE_DOC_REF",
          location: `${rel}:${i + 1}: ${line.trim()}`,
          fix: rule.fix,
        });
      }
    }
  }
  return issues;
}

function checkEmbeddedHelp(helpSrc, rel) {
  const issues = [];
  const helpLines = splitFileLines(helpSrc);
  for (let i = 0; i < helpLines.length; i += 1) {
    const line = helpLines[i];
    if (/\\n\\\\$/.test(line)) {
      issues.push({
        rule: "STALE_EMBEDDED_DOC",
        location: `${rel}:${i + 1}: ${line.trim()}`,
        fix: "Remove stray trailing backslash after `\\n\\` in embedded CLI help.",
      });
    }
    if (/--fuzzy[^\n]*CLI only/i.test(line)) {
      issues.push({
        rule: "STALE_EMBEDDED_DOC",
        location: `${rel}:${i + 1}: ${line.trim()}`,
        fix: "Update `agyrs search --fuzzy` help text to reflect MCP `type: \"fuzzy\"` support.",
      });
    }
    if (/--format[^\n]*after commit/i.test(line)) {
      issues.push({
        rule: "STALE_EMBEDDED_DOC",
        location: `${rel}:${i + 1}: ${line.trim()}`,
        fix: "`--format` runs before commit in `apply_edits`; update help wording to `before commit`.",
      });
    }
    if (RETIRED_UI_PREVIEW_RE.test(line)) {
      issues.push({
        rule: "STALE_UI_PREVIEW_REF",
        location: `${rel}:${i + 1}: ${line.trim()}`,
        fix: "Remove retired MCP Apps UI preview wording (use `unified diff preview` instead).",
      });
    }
  }

  return issues;
}

export function checkEmbeddedHelpAndSchemaDocs(helpSrc, toolsSrc, outlineCargoSrc) {
  const issues = checkEmbeddedHelp(helpSrc, "crates/agyrs-mcp/src/cli/help.rs");
  const toolsLines = splitFileLines(toolsSrc);
  for (let i = 0; i < toolsLines.length; i += 1) {
    const line = toolsLines[i];
    if (/"format"[^\n]*after commit/i.test(line)) {
      issues.push({
        rule: "STALE_EMBEDDED_DOC",
        location: `crates/agyrs-mcp/src/tools.rs:${i + 1}: ${line.trim()}`,
        fix: "`apply_edits.format` formats planned writes before commit; update schema description.",
      });
    }
    if (RETIRED_UI_PREVIEW_RE.test(line)) {
      issues.push({
        rule: "STALE_UI_PREVIEW_REF",
        location: `crates/agyrs-mcp/src/tools.rs:${i + 1}: ${line.trim()}`,
        fix: "Remove retired MCP Apps UI preview wording (use `unified diff preview` instead).",
      });
    }
  }

  const cargoLines = splitFileLines(outlineCargoSrc);
  for (let i = 0; i < cargoLines.length; i += 1) {
    const line = cargoLines[i];
    if (/lightweight \(12 formats\)/i.test(line)) {
      issues.push({
        rule: "STALE_EMBEDDED_DOC",
        location: `crates/agyrs-outline/Cargo.toml:${i + 1}: ${line.trim()}`,
        fix: "Match the Tree-sitter and lightweight outline counts to `FileLang` in `crates/agyrs-core/src/lang.rs`.",
      });
    }
  }
  return issues;
}

const RETIRED_UI_PREVIEW_RE = /\binline\s+UI\s+preview\b/i;

export function checkRetiredUiPreviewWording(entries) {
  const issues = [];
  for (const { rel, text } of entries) {
    const lines = splitFileLines(text);
    for (let i = 0; i < lines.length; i += 1) {
      if (RETIRED_UI_PREVIEW_RE.test(lines[i])) {
        issues.push({
          rule: "STALE_UI_PREVIEW_REF",
          location: `${rel}:${i + 1}: ${lines[i].trim()}`,
          fix: "Remove retired MCP Apps UI preview wording (use `unified diff preview` instead).",
        });
      }
    }
  }
  return issues;
}

const RETIRED_SHELL_CLI_DOC_RE =
  /`agyrs-shell\s+(?:audit|doctor|port-listeners|file-locks|exec|schema|--build-info|<version>)(?:\b|(?=`))/;

export function checkRetiredShellCliDocs(entries) {
  const issues = [];
  for (const { rel, text } of entries) {
    const lines = splitFileLines(text);
    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i];
      const trimmed = line.trim();
      if (rel === "crates/agyrs-shell/Cargo.toml" && /^description\s*=.*MCP server and CLI/i.test(trimmed)) {
        issues.push({
          rule: "STALE_EMBEDDED_DOC",
          location: `${rel}:${i + 1}: ${trimmed}`,
          fix: "Update agyrs-shell package description to reflect that standalone MCP server/CLI binary was retired and merged into agyrs.",
        });
      } else if (rel === "crates/agyrs-shell/tests/architecture.rs" && /\bsrc\/main\.rs\b/.test(trimmed)) {
        issues.push({
          rule: "STALE_EMBEDDED_DOC",
          location: `${rel}:${i + 1}: ${trimmed}`,
          fix: "Remove stale reference to deleted `crates/agyrs-shell/src/main.rs`.",
        });
      } else if (
        rel.startsWith("crates/agyrs-shell/src/") &&
        (trimmed.startsWith("///") || trimmed.startsWith("//!")) &&
        RETIRED_SHELL_CLI_DOC_RE.test(trimmed)
      ) {
        issues.push({
          rule: "STALE_EMBEDDED_DOC",
          location: `${rel}:${i + 1}: ${trimmed}`,
          fix: "Reference unified `agyrs` CLI commands in doc comments instead of the retired standalone `agyrs-shell` binary.",
        });
      }
    }
  }
  return issues;
}
