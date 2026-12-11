#!/usr/bin/env node
/**
 * agyrs repository hygiene & architecture guard.
 * Every failure prints: WHAT failed, WHERE it is, and HOW to fix it.
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");

const MAX_AGENTS_LINES = 150;
const MAX_NON_GOALS_LINES = 120;
const MAX_RULE_BYTES = 24_000;
const MAX_PROD_LINES = 1_000;
const MAX_SRC_DEPTH = 3;

const ALLOWED_PRELUDE_GLOBS = new Set(["rayon::prelude::*"]);
const CODE_ENGINE_CRATES = [
  "agyrs-core",
  "agyrs-verify",
  "agyrs-search",
  "agyrs-outline",
  "agyrs-edits",
  "agyrs-snapshot",
  "agyrs-analyze",
  "agyrs-lsp",
  "agyrs-mcp",
];
const CODE_ENGINE_CRATE_SET = new Set(CODE_ENGINE_CRATES);
const WINDOWS_ONLY_CRATES = new Set(["agyrs-shell", "agyrs-win32", "agyrs-app"]);
const ALLOWED_ROOT_DOCS = new Set([
  "AGENTS.md",
  "CHANGELOG.md",
  "CONTRIBUTING.md",
  "README.md",
  "README.zh-CN.md",
  "SECURITY.md",
]);
const FORBIDDEN_WORKSPACE_DIRS = ["plans", "archives", "specs/changes"];
const FORBIDDEN_BUCKET_NAMES = new Set([
  "utils.rs",
  "helpers.rs",
  "util.rs",
  "helper.rs",
  "common.rs",
  "misc.rs",
  "utils",
  "helpers",
  "common",
  "misc",
]);

const errors = [];
const rsFileCache = new Map();
const crateSrcRsCache = new Map();

function addError(rule, location, fix) {
  errors.push(`[${rule}] ${location}\n  -> Fix: ${fix}`);
}

function addIssues(issues) {
  for (const issue of issues) {
    addError(issue.rule, issue.location, issue.fix);
  }
}

function toPosix(p) {
  return path.relative(ROOT, p).split(path.sep).join("/");
}

function readUtf8(filePath) {
  return fs.readFileSync(filePath, "utf8");
}

function lineIndexAt(text, offset) {
  let count = 0;
  for (let i = 0; i < offset; i++) {
    if (text.charCodeAt(i) === 10) count++;
  }
  return count;
}

function getRsFile(filePath) {
  const abs = path.resolve(filePath);
  let entry = rsFileCache.get(abs);
  if (!entry) {
    const raw = readUtf8(abs);
    let stripped = null;
    let prodEntries = null;
    let prodCodeJoined = null;
    let prodRawJoined = null;
    entry = {
      abs,
      rel: toPosix(abs),
      raw,
      get stripped() {
        return (stripped ??= stripRustLex(raw, { maskStrings: true }));
      },
      get prodEntries() {
        return (prodEntries ??= extractProdEntriesFrom(raw, this.stripped));
      },
      get prodCodeJoined() {
        return (prodCodeJoined ??= this.prodEntries.map((e) => e.codeLine).join("\n"));
      },
      get prodRawJoined() {
        return (prodRawJoined ??= this.prodEntries.map((e) => e.rawLine).join("\n"));
      },
    };
    rsFileCache.set(abs, entry);
  }
  return entry;
}

function getRsFileCache() {
  return rsFileCache;
}

function getSrcRsFiles(srcDir) {
  const absDir = path.resolve(srcDir);
  let list = crateSrcRsCache.get(absDir);
  if (!list) {
    list = walkFiles(absDir, (_, n) => n.endsWith(".rs")).map((abs) => ({
      abs,
      rel: toPosix(abs),
      relInSrc: path.relative(absDir, abs).split(path.sep),
      testOnly: isTestOnlyRs(abs, absDir),
    }));
    crateSrcRsCache.set(absDir, list);
  }
  return list;
}

function getManagedDocFiles() {
  return [
    path.join(ROOT, "AGENTS.md"),
    path.join(ROOT, "README.md"),
    path.join(ROOT, "README.zh-CN.md"),
    path.join(ROOT, "CONTRIBUTING.md"),
    path.join(ROOT, "SECURITY.md"),
    path.join(ROOT, "CHANGELOG.md"),
    ...walkFiles(path.join(ROOT, "docs"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(ROOT, "specs"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(ROOT, "plugin"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(ROOT, "skills"), (_, n) => n.endsWith(".md")),
  ].filter((p) => fs.existsSync(p));
}

function splitFileLines(text) {
  if (!text) return [];
  return text.replace(/\r?\n$/, "").split(/\r?\n/);
}

function countLines(text) {
  return splitFileLines(text).length;
}

function walkFiles(dir, predicate = () => true) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  const stack = [dir];
  while (stack.length > 0) {
    const cur = stack.pop();
    for (const ent of fs.readdirSync(cur, { withFileTypes: true })) {
      const full = path.join(cur, ent.name);
      if (ent.isDirectory()) {
        if (ent.name === "target" || ent.name === ".git" || ent.name === "node_modules") {
          continue;
        }
        stack.push(full);
      } else if (ent.isFile() && predicate(full, ent.name)) {
        out.push(full);
      }
    }
  }
  out.sort();
  return out;
}

function parseWorkspaceMembers(cargoToml) {
  const m = cargoToml.match(/members\s*=\s*\[([\s\S]*?)\]/);
  if (!m) return [];
  return [...m[1].matchAll(/"([^"]+)"/g)].map((x) => x[1]);
}

function parseWorkspaceVersion(cargoToml) {
  const sec = cargoToml.match(/\[workspace\.package\]([\s\S]*?)(?:\n\[|$)/);
  if (!sec) return null;
  const vm = sec[1].match(/^\s*version\s*=\s*"([^"]+)"/m);
  return vm ? vm[1] : null;
}

export function loadCargoMetadataDeps(rootDir = ROOT) {
  const raw = execFileSync(
    "cargo",
    ["metadata", "--no-deps", "--format-version", "1", "--offline"],
    {
      cwd: rootDir,
      encoding: "utf8",
      maxBuffer: 32 * 1024 * 1024,
      stdio: ["ignore", "pipe", "pipe"],
    }
  );
  const meta = JSON.parse(raw);
  const byName = new Map();
  for (const pkg of meta.packages ?? []) {
    const prodDeps = new Set();
    const allWorkspaceDeps = new Set();
    for (const dep of pkg.dependencies ?? []) {
      if (!dep || typeof dep.name !== "string") continue;
      if (dep.kind === null || dep.kind === undefined) {
        prodDeps.add(dep.name);
      }
      if (dep.name.startsWith("agyrs-")) {
        allWorkspaceDeps.add(dep.name);
      }
    }
    byName.set(pkg.name, {
      prodDeps: [...prodDeps].sort(),
      allWorkspaceDeps: [...allWorkspaceDeps].sort(),
    });
  }
  return byName;
}

export function checkCrateDependencyBoundaries(members, cargoDepsByCrate) {
  const noOutlineDeps = new Set(["agyrs-search", "agyrs-edits", "agyrs-analyze"]);
  const issues = [];

  for (const member of members) {
    const crateName = path.basename(member);
    const info = cargoDepsByCrate.get(crateName);
    if (!info) {
      issues.push({
        rule: "CARGO_METADATA_MISSING",
        location: `${member}/Cargo.toml (${crateName}) missing from cargo metadata`,
        fix: "Ensure the crate name matches its directory and workspace Cargo.toml members list.",
      });
      continue;
    }

    const { prodDeps, allWorkspaceDeps } = info;
    if (crateName === "agyrs-win32" && allWorkspaceDeps.length > 0) {
      issues.push({
        rule: "WIN32_INTERNAL_DEP",
        location: `${member}/Cargo.toml depends on workspace crate(s): ${allWorkspaceDeps.join(", ")}`,
        fix: "Keep agyrs-win32 completely free of workspace agyrs-* dependencies.",
      });
    }
    if (crateName === "agyrs-shell") {
      for (const dep of allWorkspaceDeps) {
        if (dep !== "agyrs-win32" && dep !== "agyrs-core") {
          issues.push({
            rule: "SHELL_REVERSE_DEP",
            location: `${member}/Cargo.toml depends on ${dep}`,
            fix: "Keep agyrs-shell isolated from downstream code-engine crates and agyrs-app (only agyrs-win32 and agyrs-core are allowed).",
          });
        }
      }
    }
    if (CODE_ENGINE_CRATE_SET.has(crateName)) {
      for (const dep of allWorkspaceDeps) {
        if (WINDOWS_ONLY_CRATES.has(dep)) {
          issues.push({
            rule: "CROSS_ENGINE_REVERSE_DEP",
            location: `${member}/Cargo.toml reverse-depends on Windows-only crate ${dep}`,
            fix: "Remove Windows-only dependencies from code-engine crates; wire Windows integrations in agyrs-app.",
          });
        }
      }
    } else if (!WINDOWS_ONLY_CRATES.has(crateName)) {
      issues.push({
        rule: "UNCLASSIFIED_WORKSPACE_CRATE",
        location: `${member}/Cargo.toml is not registered in CODE_ENGINE_CRATES or WINDOWS_ONLY_CRATES`,
        fix: "Classify the crate in scripts/check-hygiene.mjs so reverse-dependency boundaries stay enforced.",
      });
    }

    if (crateName === "agyrs-core" && prodDeps.some((d) => d.startsWith("tree-sitter"))) {
      issues.push({
        rule: "CORE_NO_TREESITTER",
        location: `${member}/Cargo.toml depends on tree-sitter`,
        fix: "Remove tree-sitter from agyrs-core; keep C grammars quarantined to agyrs-outline.",
      });
    }
    if (noOutlineDeps.has(crateName) && prodDeps.includes("agyrs-outline")) {
      issues.push({
        rule: "STAR_LAYER_VIOLATION",
        location: `${member}/Cargo.toml directly depends on agyrs-outline`,
        fix: "Consume AST exclusively via Arc<dyn agyrs_core::AstAnalyzer>.",
      });
    }
  }

  return issues;
}

function findBalancedAttrs(prodCodeJoined, headRe) {
  const results = [];
  let match;
  while ((match = headRe.exec(prodCodeJoined)) !== null) {
    const isInner = match[1] === "!";
    let depth = 1;
    let idx = headRe.lastIndex;
    while (idx < prodCodeJoined.length && depth > 0) {
      const ch = prodCodeJoined[idx];
      if (ch === "(") depth += 1;
      else if (ch === ")") depth -= 1;
      idx += 1;
    }
    const args = prodCodeJoined.slice(headRe.lastIndex, Math.max(headRe.lastIndex, idx - 1)).trim();
    results.push({ index: match.index, raw: match[0], isInner, args });
  }
  return results;
}

// A session/worker owns these streams, requests, and OS registrations. Replaying their
// loops could duplicate output or lose completion notifications. Allow one site per function.
const OWNED_SPAWN_LOOPS = new Map([
  ["agyrs-app/src/supervisor/mod.rs:run_proxy", "one host reader per proxy connection"],
  ["agyrs-app/src/supervisor/worker.rs:spawn_worker_reader", "one stream per worker generation"],
  ["agyrs-core/src/mcp_proto/mod.rs:run_with_output_shutdown", "one framed writer per transport"],
  ["agyrs-lsp/src/transport.rs:spawn_stdin_writer", "one framed JSON-RPC writer per LSP child stdin"],
  ["agyrs-lsp/src/transport.rs:spawn_stdout_reader", "one framed JSON-RPC reader per LSP child stdout"],
  ["agyrs-lsp/src/transport.rs:spawn_stderr_reader", "one bounded ring stderr reader per LSP child"],
  ["agyrs-mcp/src/ipc/client.rs:notify_with_ack", "finite invalidation chunks"],
  ["agyrs-shell/src/session/foreground.rs:finish_in_flight", "one descendant observer per handle"],
  ["agyrs-snapshot/src/tree.rs:prefetch_subdirs_parallel", "scoped workers process a finite tree"],
  ["agyrs-win32/src/win32/iocp_reactor.rs:enqueue", "overlapped I/O belongs to its reactor"],
  ["agyrs-win32/src/win32/iocp_reactor.rs:register_job_watch", "job notifications belong to their reactor"],
]);

export function findUnreviewedSpawnLoops(rel, entries) {
  const source = entries.map(row => row.codeLine).join("\n");
  const exceptions = new Set();
  const issues = [];
  for (const call of source.matchAll(/(?:\b(?:tokio::(?:task::)?spawn|(?:std::)?thread::spawn)|\.spawn)\s*\(/g)) {
    let end = call.index + call[0].length;
    const start = end;
    let depth = 1;
    while (end < source.length && depth) {
      const c = source[end++];
      if (c === "(") depth++;
      else if (c === ")") depth--;
    }
    const body = source.slice(start, end);
    if (!/\b(?:loop|while|for)\b|\b\w+_loop\s*\(/.test(body)) continue;
    if (/\bPanicBackoff::default\s*\(/.test(body) && /\.(?:retry_after_panic|after_panic)\s*\(/.test(body)) continue;
    const prefix = source.slice(0, call.index);
    const fn = [...prefix.matchAll(/\bfn\s+(\w+)/g)].at(-1)?.[1];
    const key = rel.replace(/^crates\//, "") + ":" + fn;
    if (OWNED_SPAWN_LOOPS.has(key) && !exceptions.has(key)) {
      exceptions.add(key);
      continue;
    }
    issues.push(entries[lineIndexAt(source, call.index)].lineNo);
  }
  return issues;
}

function findDisallowedProdAttrs(prodEntries, attrName, isAllowed, fixFor) {
  const violations = [];
  const prodCodeJoined = prodEntries.map((e) => e.codeLine).join("\n");
  const pushViolation = (hit, kind) => {
    const entry = prodEntries[lineIndexAt(prodCodeJoined, hit.index)] ?? { lineNo: 1, rawLine: hit.raw };
    const item = { lineNo: entry.lineNo, rawLine: entry.rawLine.trim() };
    if (fixFor) item.fix = fixFor(kind);
    violations.push(item);
  };
  for (const hit of findBalancedAttrs(prodCodeJoined, new RegExp(`#\\s*(!?)\\s*\\[\\s*${attrName}\\s*\\(`, "g"))) {
    if (!isAllowed(hit)) pushViolation(hit, "direct");
  }
  const nestedRe = new RegExp(`\\b${attrName}\\s*\\(`);
  for (const hit of findBalancedAttrs(prodCodeJoined, /#\s*(!?)\s*\[\s*cfg_attr\s*\(/g)) {
    if (nestedRe.test(hit.args)) pushViolation(hit, "cfg_attr");
  }
  return violations;
}

export function findProdAllowViolations(rel, prodEntries) {
  return findDisallowedProdAttrs(
    prodEntries,
    "allow",
    (hit) =>
      rel === "crates/agyrs-win32/src/win32/mod.rs" &&
      hit.isInner &&
      /^unsafe_code(?:\s*,\s*reason\s*=\s*,?)?$/.test(hit.args),
    (kind) =>
      kind === "cfg_attr"
        ? "Remove #[cfg_attr(..., allow(...))] in production code and fix the underlying lint/warning cleanly."
        : "Remove #[allow(...)] in production code and fix the underlying lint/warning cleanly."
  );
}

export function findProdExpectViolations(rel, prodEntries) {
  return findDisallowedProdAttrs(
    prodEntries,
    "expect",
    (hit) =>
      rel === "crates/agyrs-edits/src/commit/fs_ops.rs" &&
      !hit.isInner &&
      /^clippy::permissions_set_readonly_false(?:\s*,\s*reason\s*=[\s\S]*)?$/.test(hit.args)
  );
}

function parseTomlKeyValues(tomlText, sectionName) {
  const out = new Map();
  let inSection = false;
  for (const line of splitFileLines(tomlText)) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    const header = trimmed.match(/^\[([^\]]+)\]$/);
    if (header) {
      inSection = header[1].trim() === sectionName;
      continue;
    }
    if (!inSection) continue;
    const eq = trimmed.indexOf("=");
    if (eq === -1) continue;
    const key = trimmed.slice(0, eq).trim();
    const rawVal = trimmed.slice(eq + 1).replace(/\s+#.*$/, "").trim();
    out.set(key, rawVal.replace(/\s+/g, " "));
  }
  return out;
}

export function checkWin32LintsLockstep(rootCargoText, win32CargoText) {
  const issues = [];
  const wsClippy = parseTomlKeyValues(rootCargoText, "workspace.lints.clippy");
  const win32Clippy = parseTomlKeyValues(win32CargoText, "lints.clippy");
  const win32Rust = parseTomlKeyValues(win32CargoText, "lints.rust");

  if (wsClippy.size === 0) {
    issues.push({
      rule: "WIN32_LINTS_LOCKSTEP",
      location: "Cargo.toml [workspace.lints.clippy] parsed empty",
      fix: "Keep [workspace.lints.clippy] populated in root Cargo.toml.",
    });
  }
  for (const [key, expectedVal] of wsClippy) {
    const actualVal = win32Clippy.get(key);
    if (actualVal !== expectedVal) {
      issues.push({
        rule: "WIN32_LINTS_LOCKSTEP",
        location: `crates/agyrs-win32/Cargo.toml [lints.clippy] ${key}=${actualVal ?? "<missing>"} (workspace expects ${expectedVal})`,
        fix: `Sync \`${key} = ${expectedVal}\` in crates/agyrs-win32/Cargo.toml [lints.clippy] with root Cargo.toml [workspace.lints.clippy].`,
      });
    }
  }
  if (win32Rust.get("unsafe_code") !== '"deny"') {
    issues.push({
      rule: "WIN32_LINTS_LOCKSTEP",
      location: `crates/agyrs-win32/Cargo.toml [lints.rust] unsafe_code=${win32Rust.get("unsafe_code") ?? "<missing>"}`,
      fix: 'Keep `unsafe_code = "deny"` in crates/agyrs-win32/Cargo.toml [lints.rust].',
    });
  }
  return issues;
}

function isTestOnlyRs(filePath, srcDir) {
  const relParts = path.relative(srcDir, filePath).split(path.sep);
  if (relParts.includes("tests")) return true;
  const base = path.basename(filePath);
  return (
    base === "tests.rs" ||
    base === "test_support.rs" ||
    base === "test_helpers.rs" ||
    base.endsWith("_tests.rs") ||
    base.endsWith("_test.rs")
  );
}

/**
 * Returns the exclusive end index of a Rust string, raw string (`r"..."`, `r#"..."#`,
 * `br#"..."#`, `cr#"..."#`), or char literal (`'a'`, `'\n'`, `'\u{...}'`, preserving
 * lifetimes like `'a` / `'static`) starting at `i`, or -1 if `src[i]` does not start one.
 */
function findRustLiteralEnd(src, i) {
  const n = src.length;
  const ch = src[i];
  const next = i + 1 < n ? src[i + 1] : "";
  const isRawPrefix =
    (ch === "r" || ((ch === "b" || ch === "c") && next === "r")) &&
    (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1]));
  if (isRawPrefix) {
    let j = ch === "r" ? i + 1 : i + 2;
    let hashes = 0;
    while (j < n && src[j] === "#") {
      hashes += 1;
      j += 1;
    }
    if (j < n && src[j] === '"') {
      j += 1;
      while (j < n) {
        if (src[j] === '"') {
          let matched = 0;
          while (matched < hashes && j + 1 + matched < n && src[j + 1 + matched] === "#") {
            matched += 1;
          }
          if (matched === hashes) return j + 1 + hashes;
        }
        j += 1;
      }
      return n;
    }
  }
  if (ch === '"') {
    let j = i + 1;
    while (j < n) {
      if (src[j] === "\\") {
        j = Math.min(n, j + 2);
        continue;
      }
      if (src[j] === '"') return j + 1;
      j += 1;
    }
    return n;
  }
  if (ch === "'") {
    if (next === "\\" && i + 2 < n && src[i + 2] !== "\n") {
      let j = i + 3;
      while (j < n && src[j] !== "\n") {
        const c = src[j];
        j += 1;
        if (c === "'") break;
      }
      return j;
    }
    if (i + 2 < n && src[i + 2] === "'" && next !== "\n") {
      return i + 3;
    }
  }
  return -1;
}

/**
 * Strips Rust comments (and optionally strings/raw strings/char literals when
 * `maskStrings` is true) while preserving exact line breaks so line numbers stay 1:1.
 */
function stripRustLex(src, { maskStrings = true } = {}) {
  const out = [];
  const n = src.length;
  let i = 0;
  let plainStart = 0;
  const flushPlain = (end) => {
    if (end > plainStart) out.push(src.slice(plainStart, end));
  };

  while (i < n) {
    const ch = src[i];
    const next = i + 1 < n ? src[i + 1] : "";

    if (ch === "/" && next === "/") {
      flushPlain(i);
      const start = i;
      i += 2;
      while (i < n && src[i] !== "\n") i += 1;
      out.push(" ".repeat(i - start));
      plainStart = i;
      continue;
    }

    if (ch === "/" && next === "*") {
      flushPlain(i);
      const start = i;
      let depth = 1;
      i += 2;
      while (i < n && depth > 0) {
        if (src[i] === "/" && i + 1 < n && src[i + 1] === "*") {
          depth += 1;
          i += 2;
        } else if (src[i] === "*" && i + 1 < n && src[i + 1] === "/") {
          depth -= 1;
          i += 2;
        } else {
          i += 1;
        }
      }
      out.push(src.slice(start, i).replace(/[^\n]/g, " "));
      plainStart = i;
      continue;
    }

    const litEnd = findRustLiteralEnd(src, i);
    if (litEnd !== -1) {
      if (maskStrings) {
        flushPlain(i);
        out.push(src.slice(i, litEnd).replace(/[^\n]/g, " "));
        plainStart = litEnd;
      }
      i = litEnd;
      continue;
    }

    i += 1;
  }

  flushPlain(n);
  return out.join("");
}

function isCfgTestPredicate(inner) {
  const compact = inner.replace(/\s+/g, "");
  if (compact === "test") return true;
  if (!compact.startsWith("all(") || !compact.endsWith(")")) return false;
  const allArgs = compact.slice(4, -1);
  let depth = 0;
  let start = 0;
  for (let i = 0; i < allArgs.length; i++) {
    const ch = allArgs[i];
    if (ch === "(") depth++;
    else if (ch === ")") depth = Math.max(0, depth - 1);
    else if (ch === "," && depth === 0) {
      if (allArgs.slice(start, i) === "test") return true;
      start = i + 1;
    }
  }
  return allArgs.slice(start) === "test";
}

function matchCfgTestAt(codeLines, startIdx) {
  const firstLine = codeLines[startIdx] ?? "";
  const head = firstLine.match(/^\s*#\s*\[\s*cfg\s*\(/);
  if (!head) return null;
  let parenDepth = 1;
  let inner = "";
  let lineIdx = startIdx;
  let pos = head[0].length;

  while (lineIdx < codeLines.length && parenDepth > 0) {
    const line = codeLines[lineIdx] ?? "";
    while (pos < line.length && parenDepth > 0) {
      const ch = line[pos];
      if (ch === "(") parenDepth++;
      else if (ch === ")") parenDepth--;
      if (parenDepth > 0) inner += ch;
      pos++;
    }
    if (parenDepth > 0) {
      lineIdx++;
      pos = 0;
    }
  }
  if (parenDepth !== 0 || !isCfgTestPredicate(inner)) return null;

  while (lineIdx < codeLines.length) {
    const line = codeLines[lineIdx] ?? "";
    while (pos < line.length && /\s/.test(line[pos])) pos++;
    if (pos < line.length) {
      if (line[pos] !== "]") return null;
      return { endLineIdx: lineIdx, rest: line.slice(pos + 1) };
    }
    lineIdx++;
    pos = 0;
  }
  return null;
}

/**
 * Extracts only production lines from a Rust source file, skipping every
 * test-only `#[cfg(test)]` / `#[cfg(all(..., test, ...))]`-annotated item
 * without truncating production code that follows.
 */
export function extractProdEntries(rawText) {
  return extractProdEntriesFrom(rawText, stripRustLex(rawText, { maskStrings: true }));
}

function extractProdEntriesFrom(rawText, strippedText) {
  const rawLines = splitFileLines(rawText);
  const codeLines = splitFileLines(strippedText);
  const entries = [];

  let skipping = false;
  let seenBrace = false;
  let braceDepth = 0;
  let pendingAttrBracketDepth = 0;
  let itemBracketDepth = 0;

  function scanItemText(segment) {
    let idx = 0;
    while (idx < segment.length && skipping) {
      const ch = segment[idx];
      if (
        !seenBrace &&
        pendingAttrBracketDepth === 0 &&
        itemBracketDepth === 0 &&
        ch === "#" &&
        segment[idx + 1] === "["
      ) {
        pendingAttrBracketDepth = 1;
        idx += 2;
        continue;
      }
      if (pendingAttrBracketDepth > 0) {
        if (ch === "[") pendingAttrBracketDepth++;
        else if (ch === "]") pendingAttrBracketDepth--;
        idx++;
        continue;
      }
      if (ch === "{") {
        seenBrace = true;
        braceDepth++;
      } else if (ch === "}") {
        if (braceDepth > 0) braceDepth--;
        if (seenBrace && braceDepth === 0) {
          skipping = false;
          seenBrace = false;
          itemBracketDepth = 0;
        }
      } else if (!seenBrace && ch === "[") {
        itemBracketDepth++;
      } else if (!seenBrace && ch === "]") {
        if (itemBracketDepth > 0) itemBracketDepth--;
      } else if (!seenBrace && itemBracketDepth === 0 && ch === ";") {
        skipping = false;
      }
      idx++;
    }
  }

  for (let i = 0; i < rawLines.length; i++) {
    const rawLine = rawLines[i];
    const codeLine = codeLines[i] ?? "";

    if (!skipping) {
      const matched = matchCfgTestAt(codeLines, i);
      if (matched !== null) {
        skipping = true;
        seenBrace = false;
        braceDepth = 0;
        pendingAttrBracketDepth = 0;
        itemBracketDepth = 0;
        i = matched.endLineIdx;
        if (matched.rest.trim().length > 0) {
          scanItemText(matched.rest);
        }
        continue;
      }
      entries.push({ lineNo: i + 1, rawLine, codeLine });
    } else {
      scanItemText(codeLine);
    }
  }

  return entries;
}

// ---------------------------------------------------------------------------
// 1. Root constitution, rule size limits, forbidden shadow docs, version sync
// ---------------------------------------------------------------------------
function checkDocsAndManifests(members) {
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

  const rootCargo = readUtf8(path.join(ROOT, "Cargo.toml"));
  const wsVersion = parseWorkspaceVersion(rootCargo);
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

const REQUIRED_REGRESSION_TESTS = [
  // Frozen historical baseline (#1-#97): do not append new regression test names here;
  // new behavior regressions are enforced by `cargo nextest`, `proptest`, and black-box E2E.
  { id: "#1", name: "wait_for_streams_drain_captures_late_pipe_bytes_without_lost_wakeup" },
  { id: "#2", name: "transient_locked_unreadable_file_self_heals_under_active_watcher_and_caps_permanent_failures" },
  { id: "#3", name: "local_apply_with_dir_policy_notifies_resident_ipc_cache" },
  { id: "#4", name: "batch_cat_file_kills_stalled_child_without_stdin_pipe_deadlock" },
  { id: "#6", name: "supervisor_recovers_from_active_worker_broken_pipe_without_exiting" },
  { id: "#7a", name: "checkpoint_rollback_respects_outside_cwd_opt_in_while_preserving_readonly_guards" },
  { id: "#7b", name: "aliased_workspace_accepts_canonical_paths_verify_cwd_and_checkpoint_paths" },
  { id: "#7c", name: "reload_cli_warns_when_hot_reload_resets_checkpoints" },
  { id: "#8", name: "job_list_sees_retained_job_immediately_after_exit_notification" },
  { id: "#9", name: "hook_post_tool_handles_multi_root_oversized_payload_and_junction_subdir" },
  { id: "#10a", name: "shared_walk_key_skips_caching_when_exclude_filters_present" },
  { id: "#10b", name: "case_only_rename_restores_permissions_and_symlink_on_rollback" },
  { id: "#11", name: "wait_for_streams_drain_captures_delayed_reader_when_job_tree_empty_or_reader_unstarted" },
  { id: "#13", name: "ipc_forwards_client_workspace_roots_for_sibling_apply_and_checkpoint" },
  { id: "#14", name: "hot_reload_env_explicit_disable_overrides_flag_without_affecting_worker" },
  { id: "#15", name: "quota_eviction_advances_floor_baseline_expiry_hint_and_rollback" },
  { id: "#16", name: "demotes_dependency_frames_and_falls_back_when_all_frames_are_in_deps" },
  { id: "#17", name: "names_view_passes_through_scope_containers_and_excludes_impl_from_private_count" },
  { id: "#18", name: "checkpoint_cross_path_rename_rollback_protects_external_before_path" },
  { id: "#19", name: "indexed_search_discloses_walk_blind_spots_like_cold_scan" },
  { id: "#20", name: "glob_incomplete_scan_banner_survives_budget_truncation" },
  { id: "#21", name: "indexed_utf8_search_skips_bomless_utf16_like_cold_scan" },
  { id: "#22", name: "ipc_client_disconnect_cancels_in_flight_tool_call" },
  { id: "#23", name: "log_read_tail_lines_and_filter_regex_render_terminal_cursor_edits" },
  { id: "#24", name: "drain_status_counts_active_ipc_and_inline_verify_calls" },
  { id: "#25", name: "ipc_server_handle_tracks_in_flight_calls_across_request_lifecycle" },
  { id: "#27", name: "port_wait_waits_for_job_finalization_on_fast_crash" },
  { id: "#28", name: "exec_batch_fits_multiple_handoffs_within_compact_screen_budget" },
  { id: "#29", name: "compacts_rust_173_non_assertion_panic_keeping_payload_line" },
  { id: "#30", name: "git_query_honors_explicit_max_results_and_validates_max_line_chars" },
  { id: "#31", name: "log_read_redecodes_retained_utf16le_and_gb18030_across_paging_tail_filter_and_verify_compact" },
  { id: "#32", name: "job_wait_incremental_cursors_and_ready_timeout_diagnostic_tail" },
  { id: "#33", name: "detect_retries_transiently_slow_local_dir_within_remaining_budget" },
  { id: "#34", name: "worker_mode_stdin_eof_drains_in_flight_ipc_inline_verify_before_closing_shell" },
  { id: "#36", name: "text_wait_stops_spinning_on_spill_cap_saturation_and_preserves_port_abort_wait" },
  { id: "#37", name: "exec_filter_regex_keeps_earliest_matches_when_exceeding_preview_budget" },
  { id: "#38", name: "historical_and_staged_callers_follow_the_diff_endpoint" },
  { id: "#39", name: "js_test_titles_are_changed_symbols_without_callers" },
  { id: "#40", name: "finds_js_directory_tests_and_cargo_contracts_without_project_specific_names" },
  { id: "#41", name: "snapshot_honors_workspace_ignore_files_in_precedence_order" },
  { id: "#42", name: "stale_patch_requires_unique_context_across_section_moves" },
  { id: "#43", name: "thin_binary_recommendation_runs_package_tests_and_explains_zero_cases" },
  { id: "#44", name: "create_honors_explicit_utf8_bom_and_overwrite_preserves_disk_bom" },
  { id: "#45", name: "publish_exclusive_new_file_fallback_does_not_delete_existing_target" },
  { id: "#46", name: "branch_and_tag_block_abbreviations_and_list_combinations_while_allowing_readonly" },
  { id: "#47", name: "bash_mode_skips_com_and_resolves_sibling_or_later_exe" },
  { id: "#48", name: "pwsh_rejects_hyphenless_builtins_aliases_and_get_verb_cmdlets_even_with_matching_exe" },
  { id: "#49", name: "real_git_bash_dag_spill_file_persists_through_downstream_handoff_and_cleans_up_on_exit" },
  { id: "#50", name: "drain_status_caches_roots_and_replays_restore_roots_on_reload_and_crash" },
  { id: "#51", name: "cold_scan_seeds_handle_fingerprint_before_concurrent_disk_write_and_never_poisons_new_fp" },
  { id: "#52", name: "invalidates_30s_cache_immediately_when_earlier_path_dir_mtime_changes" },
  { id: "#53", name: "compact_batch_with_deferred_logs_preserves_medium_success_head_and_tail_previews" },
  { id: "#54", name: "utf16le_tail_ring_odd_base_and_odd_min_offset_decode_without_mojibake" },
  { id: "#55", name: "single_tx_replace_file_with_different_case_dir_rolls_back_cleanly" },
  { id: "#56", name: "dep_graph_invalidates_cached_resolver_and_rendered_cache_when_extended_non_tsconfig_changes" },
  { id: "#57", name: "local_apply_fallback_without_dir_policy_notifies_cache" },
  { id: "#58", name: "partial_commit_rollback_failure_invalidates_workspace_ast_cache" },
  { id: "#59", name: "list_untracked_files_strips_truncation_markers_and_reports_timeout_or_failure" },
  { id: "#60", name: "windows_hot_index_aligns_mismatched_sub_prefix_casing_and_keeps_search_scopes_consistent" },
  { id: "#61", name: "edit_scope_accepts_ts_js_decorated_declarations_and_rejects_shared_lines" },
  { id: "#62", name: "ipc_server_drain_then_shutdown_waits_cancel_grace_for_rollback" },
  { id: "#63", name: "checkpoint_lock_wait_does_not_block_has_active_checkpoints" },
  { id: "#64", name: "best_effort_strict_syntax_drops_descendant_create_of_failed_rename" },
  { id: "#65", name: "trailing_ws_fallback_rejects_mid_line_identifier_prefix_match" },
  { id: "#66", name: "direct_spawn_excludes_cmd_exe_and_flags_msys_at_and_plus_pathconv" },
  { id: "#67", name: "redacts_mixed_case_powershell_env_assignments" },
  { id: "#68", name: "quick_outline_binds_ast_cache_entry_to_handle_fingerprint_without_toctou_poisoning" },
  { id: "#69", name: "edit_scope_supports_ts_ambient_go_const_var_python_assignment_and_ruby_singleton" },
  { id: "#70", name: "lowercase_windows_drive_write_through_updates_incrementally_without_full_rescan" },
  { id: "#71", name: "dep_graph_reloads_when_initially_missing_extended_non_tsconfig_is_created" },
  { id: "#72", name: "closed_during_handoff_waits_for_job_settlement_and_discards_without_ghost_records" },
  { id: "#73", name: "cas_phase2_catches_concurrent_create_symlink_change_vacate_propagation_and_rename_boundary" },
  { id: "#74", name: "pack_out_resolves_relative_to_cwd_and_notifies_resident_ipc_cache" },
  { id: "#75", name: "pack_diff_with_directory_scope_only_packs_changed_files" },
  { id: "#76", name: "refs_propagates_definition_truncation_and_pushes_disk_scope_filter" },
  { id: "#77", name: "strip_cwd_prefix_handles_non_ascii_sibling_paths_without_panic" },
  { id: "#78", name: "warning_locations_do_not_hijack_error_anchor_or_drop_real_errors" },
  { id: "#79", name: "apply_edits_cancels_while_waiting_for_file_lock_without_mutating_disk" },
  { id: "#80", name: "hook_post_tool_invalidates_subrepo_session_from_parent_workspace_cwd" },
  { id: "#81", name: "inline_verify_sets_no_ipc_preventing_nested_apply_verify_deadlock" },
  { id: "#82", name: "supervisor_keeps_cancelled_mutating_tool_in_flight_until_worker_reply_or_crash" },
  { id: "#83", name: "utf16le_min_offset_mid_surrogate_skips_orphaned_low_surrogate_without_replacement" },
  { id: "#84", name: "root_tsconfig_base_url_dot_resolves_bare_imports_without_paths" },
  { id: "#85", name: "qualified_caller_filter_keeps_uppercase_const_and_rust_value_receivers" },
  { id: "#86", name: "barrel_expansion_binds_ast_cache_to_handle_fingerprint" },
  { id: "#87", name: "dropped_inline_verify_rollback_still_notifies_workspace_engine_cache" },
  { id: "#88", name: "inline_verify_and_pwsh_which_demote_windowsapps_like_exec" },
  { id: "#89", name: "refs_disk_walk_with_paths_includes_discovered_barrels_in_resolver" },
  { id: "#90", name: "quick_outline_warm_index_falls_back_when_workspace_has_unreadable_entries" },
  { id: "#91", name: "rollback_case_rename_with_edits_atomic_backup_restore_and_recovery_preservation" },
  { id: "#92", name: "rust_pub_mod_only_barrel_promotes_importers_with_real_ts_analyzer" },
  { id: "#93", name: "rust_private_mod_suppresses_inner_exports_while_keeping_macro_export" },
  { id: "#94", name: "pack_tight_budget_caps_tree_and_never_starves_files" },
  { id: "#95", name: "snapshot_full_starts_with_stable_prefix_when_capped" },
  { id: "#96", name: "inline_verify_job_handoff_preserves_warnings_sig_impact_and_diff" },
  { id: "#97", name: "countless_patch_skips_separator_trailing_blanks_and_accepts_context_header" },
];

function checkRequiredRegressionTests() {
  const remaining = new Set(REQUIRED_REGRESSION_TESTS.map((a) => a.name));
  const rsFiles = walkFiles(path.join(ROOT, "crates"), (_, name) => name.endsWith(".rs"));
  for (const rsFile of rsFiles) {
    if (remaining.size === 0) break;
    const cached = getRsFile(rsFile);
    if (![...remaining].some((name) => cached.raw.includes(name))) continue;
    // Match a function together with its contiguous outer attributes.
    const annotatedFunctions = /((?:#\s*\[[^\[\]]*\]\s*)+)(?:pub(?:\s*\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)\s*\(/g;
    for (const [, attributes, name] of cached.stripped.matchAll(annotatedFunctions)) {
      const registered = /#\s*\[\s*(?:tokio\s*::\s*)?test\s*(?:\([^)]*\)\s*)?\]/.test(attributes);
      const ignored = /#\s*\[\s*ignore\s*(?:=\s*)?\]/.test(attributes);
      if (registered && !ignored) remaining.delete(name);
    }
  }

  for (const { id, name } of REQUIRED_REGRESSION_TESTS) {
    if (remaining.has(name)) {
      addError(
        "REGRESSION_TEST_ANCHOR_MISSING",
        `Required regression test anchor ${id} (\`fn ${name}\`) has no active #[test] or #[tokio::test] annotation under crates/`,
        `Restore \`fn ${name}\` with its test attribute in crates/ or update REQUIRED_REGRESSION_TESTS in scripts/check-hygiene.mjs.`
      );
    }
  }
}

// ---------------------------------------------------------------------------
// 2b. Executable Non-Goal invariants (replacing prose rules with static guards)
// ---------------------------------------------------------------------------
function checkEnforcedNonGoals() {
  // 1. agyrs-core must stay free of MCP tool schema / registry definitions.
  const coreSchemaRe = /\b(?:ToolSpec|TOOL_SPECS|ToolAnnotations)\b|"inputSchema"|"anthropic\/alwaysLoad"/;
  for (const f of getSrcRsFiles(path.join(ROOT, "crates", "agyrs-core", "src"))) {
    if (f.testOnly) continue;
    for (const { lineNo, rawLine } of getRsFile(f.abs).prodEntries) {
      const trimmed = rawLine.trim();
      if (trimmed.startsWith("//")) continue;
      if (coreSchemaRe.test(rawLine)) {
        addError(
          "CORE_NO_TOOL_SCHEMAS",
          `${f.rel}:${lineNo}: ${trimmed}`,
          "Keep MCP tool schemas, ToolSpec, and ToolAnnotations out of L0 agyrs-core (define them in agyrs-mcp or agyrs-shell)."
        );
      }
    }
  }

  // 2. One-shot CLI modules under crates/agyrs-mcp/src/cli must keep workspace_engine = None.
  for (const f of getSrcRsFiles(path.join(ROOT, "crates", "agyrs-mcp", "src"))) {
    if (f.testOnly || f.relInSrc[0] !== "cli") continue;
    for (const { lineNo, rawLine, codeLine } of getRsFile(f.abs).prodEntries) {
      if (/\bWorkspaceEngine::global\b|\bworkspace_engine\s*:\s*Some\s*\(/.test(codeLine)) {
        addError(
          "CLI_NO_WORKSPACE_ENGINE",
          `${f.rel}:${lineNo}: ${rawLine.trim()}`,
          "Keep one-shot CLI calls on workspace_engine = None; reuse warm RAM indexes only via explicit `agyrs mcp --ipc`."
        );
      }
    }
  }

  // 3. Production code across crates/ must never write/reference `.agyrs` hidden repo caches,
  //    must never store `gix_odb::Store` in a struct/enum/static, and must bind
  //    `ServerJob::attach_current_process` into a static OnceLock.
  const allCratesDir = path.join(ROOT, "crates");
  for (const crateEnt of fs.readdirSync(allCratesDir, { withFileTypes: true })) {
    if (!crateEnt.isDirectory()) continue;
    const crateName = crateEnt.name;
    const srcDir = path.join(allCratesDir, crateName, "src");
    if (!fs.existsSync(srcDir)) continue;

    for (const f of getSrcRsFiles(srcDir)) {
      if (f.testOnly) continue;
      const { rel, prodEntries, prodCodeJoined } = getRsFile(f.abs);

      for (const { lineNo, rawLine } of prodEntries) {
        const trimmed = rawLine.trim();
        if (trimmed.startsWith("//")) continue;
        if (/["'](?:[^"'\n]*[\\/])?\.agyrs(?:[\\/][^"'\n]*)?["']/.test(rawLine)) {
          addError(
            "NO_DOT_AGYRS_IN_PROD",
            `${rel}:${lineNo}: ${trimmed}`,
            "Keep persistent indexes, checkpoints, spill files, and hook state in external PLUGIN_DATA private storage; never write `.agyrs` files into user repos."
          );
        }
      }

      if (prodCodeJoined.includes("gix_odb::Store")) {
        for (const sm of prodCodeJoined.matchAll(
          /\b(?:struct|enum)\s+([A-Za-z0-9_]+)[^{;]*\{([\s\S]*?)\n\}/g
        )) {
          if (/\bgix_odb::Store\b/.test(sm[2])) {
            addError(
              "NO_PERSISTENT_ODB_STORE",
              `${rel}: type ${sm[1]} stores gix_odb::Store`,
              "Construct gix_odb::Store ephemerally per request so packfile mmaps are never held across calls."
            );
          }
        }
        for (const { lineNo, rawLine, codeLine } of prodEntries) {
          if (/\bstatic\b/.test(codeLine) && /\bgix_odb::Store\b/.test(codeLine)) {
            addError(
              "NO_PERSISTENT_ODB_STORE",
              `${rel}:${lineNo}: ${rawLine.trim()}`,
              "Never hold gix_odb::Store in a static; open and drop it within a single request."
            );
          }
        }
      }

      if (crateName !== "agyrs-win32" && /\bServerJob::attach_current_process\b/.test(prodCodeJoined)) {
        const hasStaticOnceLock =
          /\bstatic\s+[A-Z0-9_]+\s*:\s*(?:std::sync::)?OnceLock\s*<[^>]*ServerJob[^>]*>/.test(
            prodCodeJoined
          );
        if (!hasStaticOnceLock) {
          addError(
            "SERVER_JOB_GLOBAL_ONCELOCK",
            `${rel}: calls ServerJob::attach_current_process without a static OnceLock<...ServerJob...>`,
            "Bind process-wide ServerJob into a static OnceLock (e.g. OUTER_SERVER_JOB / SUPERVISOR_SERVER_JOB) so it is never dropped early."
          );
        }
      }
    }
  }

  // 4. MCP stdio server modules must never call print! / println! in production code.
  const mcpServerFiles = [
    ...getSrcRsFiles(path.join(ROOT, "crates", "agyrs-shell", "src"))
      .filter((f) => !f.testOnly && f.relInSrc[0] === "mcp")
      .map((f) => f.abs),
    path.join(ROOT, "crates", "agyrs-mcp", "src", "protocol.rs"),
    path.join(ROOT, "crates", "agyrs-app", "src", "session.rs"),
  ];
  for (const rs of mcpServerFiles) {
    if (!fs.existsSync(rs)) continue;
    const { rel, prodEntries } = getRsFile(rs);
    for (const { lineNo, rawLine, codeLine } of prodEntries) {
      if (/\b(?:print|println)!\s*\(/.test(codeLine)) {
        addError(
          "NO_STDOUT_PRINT_IN_MCP_SERVER",
          `${rel}:${lineNo}: ${rawLine.trim()}`,
          "Never write logs to MCP stdout via print!/println!; use structured JSON-RPC framing or stderr."
        );
      }
    }
  }

  // 5. Binary entrypoints must intercept CONSOLE_BREAK_HELPER_ARG before initializing Tokio,
  //    and CLI exit paths must flush stdio and call std::process::exit.
  for (const rel of ["crates/agyrs-app/src/windows.rs"]) {
    const prodCode = getRsFile(path.join(ROOT, ...rel.split("/"))).prodCodeJoined;
    const breakIdx = prodCode.indexOf("CONSOLE_BREAK_HELPER_ARG");
    const runtimeMatch = prodCode.match(/\b(?:tokio::runtime::|build_cli_runtime\s*\(|build_mcp_runtime\s*\()/);
    const runtimeIdx = runtimeMatch ? runtimeMatch.index : -1;
    if (breakIdx === -1 || (runtimeIdx !== -1 && breakIdx > runtimeIdx)) {
      addError(
        "CONSOLE_BREAK_BEFORE_TOKIO",
        `${rel}: CONSOLE_BREAK_HELPER_ARG must be intercepted before Tokio runtime creation`,
        `Check CONSOLE_BREAK_HELPER_ARG at the top of ${rel} before starting any Tokio runtime.`
      );
    }
    if (!prodCode.includes("std::process::exit(")) {
      addError(
        "CLI_FLUSH_AND_EXIT",
        `${rel}: missing explicit std::process::exit(...)`,
        `Flush stdout/stderr and call std::process::exit(...) before exiting ${rel}.`
      );
    }
  }
  const mcpLibRel = "crates/agyrs-mcp/src/lib.rs";
  const mcpLibProd = getRsFile(path.join(ROOT, ...mcpLibRel.split("/"))).prodCodeJoined;
  if (!mcpLibProd.includes(".flush()") || !mcpLibProd.includes("std::process::exit(")) {
    addError(
      "CLI_FLUSH_AND_EXIT",
      `${mcpLibRel}: CLI/MCP exit helper must flush stdio and call std::process::exit(...)`,
      `Ensure ${mcpLibRel} flushes stdout/stderr and exits via std::process::exit(...).`
    );
  }

  // 6. All async audit writes must go through audit::spawn_audit_append (barrier-registered).
  const auditModRel = "crates/agyrs-shell/src/audit/mod.rs";
  const auditModProd = getRsFile(path.join(ROOT, ...auditModRel.split("/"))).prodCodeJoined;
  if (/\bappend_audit_to\b/.test(auditModProd)) {
    addError(
      "AUDIT_SPAWN_BARRIER_ONLY",
      `${auditModRel}: must not re-export raw append_audit_to`,
      "Export only spawn_audit_append from audit/mod.rs so every async audit write registers with the flush barrier synchronously."
    );
  }
  for (const f of getSrcRsFiles(path.join(ROOT, "crates", "agyrs-shell", "src"))) {
    if (f.testOnly || f.rel === "crates/agyrs-shell/src/audit/storage.rs") continue;
    for (const { lineNo, rawLine, codeLine } of getRsFile(f.abs).prodEntries) {
      if (/\bappend_audit_to\b/.test(codeLine)) {
        addError(
          "AUDIT_SPAWN_BARRIER_ONLY",
          `${f.rel}:${lineNo}: ${rawLine.trim()}`,
          "Call audit::spawn_audit_append instead of append_audit_to so flush_audit barrier registration stays synchronous."
        );
      }
    }
  }
}

function checkMarkdownLinksAndSpecs(managedDocFiles) {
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

  checkRequiredRegressionTests();
  checkEnforcedNonGoals();
}

// ---------------------------------------------------------------------------
// 3. Crate dependency boundaries & Rust production code hygiene
// ---------------------------------------------------------------------------
export function findProdUnwraps(prodEntries) {
  return prodEntries.filter(({ codeLine }) => /\.\s*unwrap\s*\(\s*\)/.test(codeLine));
}
function checkCratesAndRustHygiene(members, rootCargoText) {
  addIssues(checkCrateDependencyBoundaries(members, loadCargoMetadataDeps(ROOT)));
  const win32CargoPath = path.join(ROOT, "crates", "agyrs-win32", "Cargo.toml");
  if (fs.existsSync(win32CargoPath)) {
    addIssues(checkWin32LintsLockstep(rootCargoText, readUtf8(win32CargoPath)));
  }

  for (const member of members) {
    const crateName = path.basename(member);
    const srcDir = path.join(ROOT, member, "src");
    if (!fs.existsSync(srcDir)) continue;

    for (const f of getSrcRsFiles(srcDir)) {
      const { abs, rel, relInSrc, testOnly } = f;

      // Check forbidden bucket names (both files & dirs in src/)
      if (relInSrc.some((seg) => FORBIDDEN_BUCKET_NAMES.has(seg.toLowerCase()))) {
        addError(
          "FORBIDDEN_BUCKET_NAME",
          rel,
          "Rename this file/directory to a specific capability name (never utils/helpers/common/misc)."
        );
      }

      if (testOnly) continue;

      if (relInSrc.length > MAX_SRC_DEPTH) {
        addError(
          "SRC_DEPTH",
          `${rel} has src/ depth ${relInSrc.length} (limit ${MAX_SRC_DEPTH})`,
          "Flatten nested module directories so every production file stays within 3 levels under src/."
        );
      }

      const { prodEntries, prodCodeJoined } = getRsFile(abs);

      for (const line of findUnreviewedSpawnLoops(rel, prodEntries)) {
        addError("UNREVIEWED_SPAWN_LOOP", `${rel}:${line}`,
          "Supervise a restartable service with PanicBackoff, or register its single-owner lifetime in OWNED_SPAWN_LOOPS.");
      }
      if (prodEntries.length > MAX_PROD_LINES) {
        addError(
          "FILE_TOO_LONG",
          `${rel} has ${prodEntries.length} production lines (limit ${MAX_PROD_LINES})`,
          "Split this file along clear sub-usecases into cohesive sibling modules (target 400-600 lines)."
        );
      }

      for (const { lineNo, rawLine, codeLine } of prodEntries) {
        const trimmedCode = codeLine.trim();
        if (!trimmedCode) continue;

        if (/\bcfg\s*\(\s*unix\s*\)|\btarget_os\s*=\s*"(?:linux|macos)"/.test(trimmedCode)) {
          addError(
            "WINDOWS_ONLY_CFG",
            `${rel}:${lineNo}: ${rawLine.trim()}`,
            "agyrs is Windows-only; remove Linux/macOS/Unix conditional compilation branches from production code."
          );
        }

        if (/\bpub\s+use\s+[^;]*::\*/.test(trimmedCode)) {
          addError(
            "GLOB_REEXPORT",
            `${rel}:${lineNo}: ${rawLine.trim()}`,
            "Replace `pub use ...::*` with explicit named re-exports."
          );
        } else {
          const gm = trimmedCode.match(/\buse\s+([^;]+::\*)/);
          if (gm && !ALLOWED_PRELUDE_GLOBS.has(gm[1].trim())) {
            addError(
              "GLOB_IMPORT",
              `${rel}:${lineNo}: ${rawLine.trim()}`,
              "Replace wildcard import with explicit named imports (only rayon::prelude::* is allowed)."
            );
          }
        }
      }

      for (const { lineNo, rawLine } of findProdUnwraps(prodEntries)) {
        addError("PROD_UNWRAP", `${rel}:${lineNo}: ${rawLine.trim()}`,
          "Handle None/Err explicitly or document the invariant with expect().");
      }

      // Production #[allow(...)] / #[expect(...)] checks on stripped production code.
      for (const violation of findProdAllowViolations(rel, prodEntries)) {
        addError("PROD_ALLOW", `${rel}:${violation.lineNo}: ${violation.rawLine}`, violation.fix);
      }

      for (const violation of findProdExpectViolations(rel, prodEntries)) {
        addError(
          "PROD_EXPECT",
          `${rel}:${violation.lineNo}: ${violation.rawLine}`,
          "Remove unwhitelisted #[expect(...)] in production code and fix the underlying lint cleanly."
        );
      }

      // Check serde(deny_unknown_fields) combined with serde(flatten) on the same struct
      for (const sm of prodCodeJoined.matchAll(
        /#\[serde\([^\]]*deny_unknown_fields[^\]]*\)\][\s\S]{0,300}?struct\s+([A-Za-z0-9_]+)\s*\{([\s\S]*?)\n\}/g
      )) {
        if (/#\[serde\([^\]]*flatten[^\]]*\)\]/.test(sm[2])) {
          addError(
            "SERDE_FLATTEN_DENY",
            `${rel} struct ${sm[1]} combines deny_unknown_fields with flatten`,
            "Remove #[serde(deny_unknown_fields)] on flattened structs or perform manual strict field parsing."
          );
        }
      }
    }

    // Intra-crate top-level module cycle check for code engine crates
    // (agyrs-shell already enforces a stricter 7-tier DAG via tests/architecture.rs)
    if (crateName !== "agyrs-shell") {
      checkIntraCrateModuleCycles(crateName, srcDir);
    }
  }
}

function splitTopLevelCommas(body) {
  const parts = [];
  let depth = 0;
  let start = 0;
  for (let i = 0; i < body.length; i++) {
    const ch = body[i];
    if (ch === "{") depth++;
    else if (ch === "}") depth--;
    else if (ch === "," && depth === 0) {
      parts.push(body.slice(start, i));
      start = i + 1;
    }
  }
  parts.push(body.slice(start));
  return parts;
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

function collectSuperGroupTargets(body, remainingHops, targets) {
  for (const part of splitTopLevelCommas(body)) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    let cursor = trimmed;
    let hops = remainingHops;
    while (cursor.startsWith("super::")) {
      hops--;
      cursor = cursor.slice("super::".length).trimStart();
    }
    if (cursor.startsWith("{") && cursor.endsWith("}")) {
      if (hops >= 0) {
        collectSuperGroupTargets(cursor.slice(1, -1), hops, targets);
      }
      continue;
    }
    if (hops === 0) {
      const seg = cursor.match(/^([a-zA-Z0-9_]+)/);
      if (seg && seg[1] !== "self" && seg[1] !== "super") {
        targets.add(seg[1]);
      }
    }
  }
}

function scanSuperTargets(prodCodeText, baseDepth, targets) {
  let braceDepth = 0;
  const inlineModDepths = [];
  let expectModName = false;
  let pendingModBody = false;

  const isIdentStart = (ch) =>
    (ch >= "a" && ch <= "z") || (ch >= "A" && ch <= "Z") || ch === "_";
  const isIdentChar = (ch) => isIdentStart(ch) || (ch >= "0" && ch <= "9");

  let i = 0;
  let prevNonWs = "";
  let prevWasDoubleColon = false;
  while (i < prodCodeText.length) {
    const ch = prodCodeText[i];
    if (ch === " " || ch === "\t" || ch === "\r" || ch === "\n") {
      i++;
      continue;
    }
    if (ch === ":" && prodCodeText[i + 1] === ":") {
      prevNonWs = ":";
      prevWasDoubleColon = true;
      expectModName = false;
      pendingModBody = false;
      i += 2;
      continue;
    }
    if (ch === "{") {
      braceDepth++;
      if (pendingModBody) {
        inlineModDepths.push(braceDepth);
        pendingModBody = false;
      }
      expectModName = false;
      prevNonWs = "{";
      prevWasDoubleColon = false;
      i++;
      continue;
    }
    if (ch === "}") {
      if (
        inlineModDepths.length > 0 &&
        inlineModDepths[inlineModDepths.length - 1] === braceDepth
      ) {
        inlineModDepths.pop();
      }
      if (braceDepth > 0) braceDepth--;
      expectModName = false;
      pendingModBody = false;
      prevNonWs = "}";
      prevWasDoubleColon = false;
      i++;
      continue;
    }
    if (ch === ";") {
      expectModName = false;
      pendingModBody = false;
      prevNonWs = ";";
      prevWasDoubleColon = false;
      i++;
      continue;
    }
    if (isIdentStart(ch)) {
      const start = i;
      while (i < prodCodeText.length && isIdentChar(prodCodeText[i])) i++;
      const word = prodCodeText.slice(start, i);

      if (expectModName) {
        expectModName = false;
        pendingModBody = true;
        prevNonWs = word;
        prevWasDoubleColon = false;
        continue;
      }
      if (word === "mod" && prevNonWs !== "." && prevNonWs !== "#" && !prevWasDoubleColon) {
        expectModName = true;
        pendingModBody = false;
        prevNonWs = word;
        prevWasDoubleColon = false;
        continue;
      }
      pendingModBody = false;

      if (word === "super" && prevNonWs !== "." && prevNonWs !== "#" && !prevWasDoubleColon) {
        let cursor = i;
        let hops = 0;
        let matched = true;
        while (matched) {
          let ws = cursor;
          while (ws < prodCodeText.length && /\s/.test(prodCodeText[ws])) ws++;
          if (prodCodeText[ws] === ":" && prodCodeText[ws + 1] === ":") {
            hops++;
            cursor = ws + 2;
            while (cursor < prodCodeText.length && /\s/.test(prodCodeText[cursor])) cursor++;
            if (
              prodCodeText.startsWith("super", cursor) &&
              !isIdentChar(prodCodeText[cursor + 5] ?? "")
            ) {
              cursor += 5;
              continue;
            }
          }
          matched = false;
        }
        if (hops > 0) {
          const effectiveDepth = baseDepth + inlineModDepths.length;
          if (prodCodeText[cursor] === "{") {
            let grpDepth = 1;
            let grpEnd = cursor + 1;
            while (grpEnd < prodCodeText.length && grpDepth > 0) {
              if (prodCodeText[grpEnd] === "{") grpDepth++;
              else if (prodCodeText[grpEnd] === "}") grpDepth--;
              grpEnd++;
            }
            if (grpDepth === 0 && hops <= effectiveDepth) {
              collectSuperGroupTargets(
                prodCodeText.slice(cursor + 1, grpEnd - 1),
                effectiveDepth - hops,
                targets
              );
              i = grpEnd;
              prevNonWs = "}";
              prevWasDoubleColon = false;
              continue;
            }
          } else if (hops === effectiveDepth && isIdentStart(prodCodeText[cursor] ?? "")) {
            let identEnd = cursor;
            while (identEnd < prodCodeText.length && isIdentChar(prodCodeText[identEnd])) {
              identEnd++;
            }
            const seg = prodCodeText.slice(cursor, identEnd);
            if (seg !== "self" && seg !== "super") {
              targets.add(seg);
            }
            i = identEnd;
            prevNonWs = seg;
            prevWasDoubleColon = false;
            continue;
          } else {
            i = cursor;
            prevNonWs = ":";
            prevWasDoubleColon = true;
            continue;
          }
        }
      }

      prevNonWs = word;
      prevWasDoubleColon = false;
      continue;
    }

    expectModName = false;
    pendingModBody = false;
    prevNonWs = ch;
    prevWasDoubleColon = false;
    i++;
  }
}

export function extractCrateTargets(prodCodeText, { includeSuper = false, moduleDepth = 0 } = {}) {
  const targets = new Set();

  for (const m of prodCodeText.matchAll(/\bcrate::([a-zA-Z0-9_]+)/g)) {
    targets.add(m[1]);
  }
  for (const m of prodCodeText.matchAll(/\buse\s+crate::\{([\s\S]*?)\}\s*;/g)) {
    for (const part of splitTopLevelCommas(m[1])) {
      const seg = part.trim().match(/^([a-zA-Z0-9_]+)/);
      if (seg && seg[1] !== "self" && seg[1] !== "super") {
        targets.add(seg[1]);
      }
    }
  }

  const baseDepth = moduleDepth > 0 ? moduleDepth : includeSuper ? 1 : 0;
  if (baseDepth > 0) {
    scanSuperTargets(prodCodeText, baseDepth, targets);
  }

  return targets;
}

function tarjanScc(nodes, adj) {
  let index = 0;
  const indices = new Map();
  const lowlink = new Map();
  const onStack = new Set();
  const stack = [];
  const sccs = [];

  function strongConnect(v) {
    indices.set(v, index);
    lowlink.set(v, index);
    index++;
    stack.push(v);
    onStack.add(v);

    for (const w of [...adj.get(v)].sort()) {
      if (!indices.has(w)) {
        strongConnect(w);
        lowlink.set(v, Math.min(lowlink.get(v), lowlink.get(w)));
      } else if (onStack.has(w)) {
        lowlink.set(v, Math.min(lowlink.get(v), indices.get(w)));
      }
    }

    if (lowlink.get(v) === indices.get(v)) {
      const comp = [];
      while (true) {
        const w = stack.pop();
        onStack.delete(w);
        comp.push(w);
        if (w === v) break;
      }
      sccs.push(comp.sort());
    }
  }

  for (const v of nodes) {
    if (!indices.has(v)) {
      strongConnect(v);
    }
  }
  return sccs;
}

function findShortestCycleInScc(scc, adj) {
  const members = new Set(scc);
  const start = scc[0];
  const queue = [[start, [start]]];
  const visited = new Set([start]);

  while (queue.length > 0) {
    const [node, pathNodes] = queue.shift();
    for (const next of [...adj.get(node)].sort()) {
      if (!members.has(next)) continue;
      if (next === start) {
        return [...pathNodes, start];
      }
      if (!visited.has(next)) {
        visited.add(next);
        queue.push([next, [...pathNodes, next]]);
      }
    }
  }
  return [...scc, start];
}

function checkIntraCrateModuleCycles(crateName, srcDir) {
  const mods = new Set();
  for (const ent of fs.readdirSync(srcDir, { withFileTypes: true })) {
    if (
      ent.name === "lib.rs" ||
      ent.name === "main.rs" ||
      ent.name === "tests" ||
      ent.name === "tests.rs" ||
      ent.name.endsWith("_tests.rs")
    ) {
      continue;
    }
    if (ent.isDirectory()) mods.add(ent.name);
    else if (ent.isFile() && ent.name.endsWith(".rs")) mods.add(ent.name.slice(0, -3));
  }

  const adj = new Map([...mods].map((m) => [m, new Set()]));
  for (const f of getSrcRsFiles(srcDir)) {
    if (f.testOnly) continue;
    const top = f.relInSrc[0];
    const m = f.relInSrc.length === 1 ? top.slice(0, -3) : top;
    if (!mods.has(m)) continue;
    const lastSeg = f.relInSrc[f.relInSrc.length - 1];
    const moduleDepth = lastSeg === "mod.rs" ? f.relInSrc.length - 1 : f.relInSrc.length;
    for (const target of extractCrateTargets(getRsFile(f.abs).prodCodeJoined, { moduleDepth })) {
      if (mods.has(target) && target !== m) {
        adj.get(m).add(target);
      }
    }
  }

  const sortedMods = [...mods].sort();
  const sccs = tarjanScc(sortedMods, adj).filter((comp) => comp.length >= 2);
  const canonicalCycles = sccs
    .map((comp) => `${crateName}: ${findShortestCycleInScc(comp, adj).join(" -> ")}`)
    .sort();

  for (const cyc of canonicalCycles) {
    addError(
      "INTRA_CRATE_CYCLE",
      cyc,
      "Break this mutual module import by extracting shared types/helpers into a lower-level module or moving orchestration upward."
    );
  }
}

function checkWindowsScripts() {
  const scriptsDir = path.join(ROOT, "scripts");
  const ps1Files = walkFiles(scriptsDir, (_, name) => name.endsWith(".ps1"));
  for (const file of ps1Files) {
    const rel = toPosix(file);
    const buf = fs.readFileSync(file);
    const hasBom = buf.length >= 3 && buf[0] === 0xef && buf[1] === 0xbb && buf[2] === 0xbf;
    let hasNonAscii = false;
    for (let i = hasBom ? 3 : 0; i < buf.length; i += 1) {
      if (buf[i] >= 0x80) {
        hasNonAscii = true;
        break;
      }
    }
    if (hasNonAscii && !hasBom) {
      addError(
        "PS1_NON_ASCII_NO_BOM",
        rel,
        "Either keep `.ps1` scripts pure ASCII or save with a UTF-8 BOM so Windows PowerShell 5.1 does not misdecode them under the system ANSI/GBK code page."
      );
    }
  }
}

// ---------------------------------------------------------------------------
// 5. Reachable failure-hint exits, Rust SSOT lockstep & build provenance
// ---------------------------------------------------------------------------
function parseRustConstInt(src, name, fileRel) {
  const re = new RegExp(`\\bpub\\s+const\\s+${name}\\s*:\\s*[a-z0-9_]+\\s*=\\s*([^;]+);`);
  const m = src.match(re);
  if (!m) {
    addError(
      "SSOT_CONST_PARSE",
      `Could not parse \`pub const ${name}\` from ${fileRel}`,
      `Keep \`pub const ${name}: ... = ...;\` in ${fileRel} or update scripts/check-hygiene.mjs.`
    );
    return null;
  }
  const expr = m[1].trim();
  const parts = expr.split("*").map((s) => s.trim().replace(/_/g, ""));
  if (parts.length === 0 || parts.some((p) => !/^\d+$/.test(p))) {
    addError(
      "SSOT_CONST_PARSE",
      `Unsupported integer expression for \`${name}\` in ${fileRel}: ${expr}`,
      `Use a plain integer literal or product expression in ${fileRel} or update parser in scripts/check-hygiene.mjs.`
    );
    return null;
  }
  return parts.reduce((acc, p) => acc * Number(p), 1);
}

function parsePsStringArray(src, varName, fileRel) {
  const re = new RegExp(`\\$${varName}\\s*=\\s*@\\(([\\s\\S]*?)\\)`);
  const m = src.match(re);
  if (!m) {
    addError(
      "SYNC_CONST_PARSE",
      `Could not parse \`$${varName} = @(...)\` from ${fileRel}`,
      `Keep \`$${varName} = @(...)\` in ${fileRel} or update scripts/check-hygiene.mjs.`
    );
    return null;
  }
  return [...m[1].matchAll(/"([a-z0-9_]+)"/g)].map((x) => x[1]);
}

function diffSets(actualIterable, expectedIterable) {
  const actual = new Set(actualIterable);
  const expected = new Set(expectedIterable);
  const missing = [...expected].filter((x) => !actual.has(x)).sort();
  const extra = [...actual].filter((x) => !expected.has(x)).sort();
  return { ok: missing.length === 0 && extra.length === 0, missing, extra };
}

function formatSetDiff(diff) {
  const details = [];
  if (diff.missing.length > 0) details.push(`missing=[${diff.missing.join(", ")}]`);
  if (diff.extra.length > 0) details.push(`extra=[${diff.extra.join(", ")}]`);
  return details.join("; ");
}

function assertExactStringSet(rule, location, actualIterable, expectedIterable, fix) {
  const diff = diffSets(actualIterable, expectedIterable);
  if (!diff.ok) {
    addError(rule, `${location} (${formatSetDiff(diff)})`, fix);
  }
}

function loadRustSsot() {
  const coreLimitsRel = "crates/agyrs-core/src/limits.rs";
  const shellLimitsRel = "crates/agyrs-shell/src/shared/limits.rs";
  const codeToolsRel = "crates/agyrs-mcp/src/tools.rs";
  const shellToolsRel = "crates/agyrs-shell/src/shared/tools.rs";
  const appRegistryRel = "crates/agyrs-app/src/registry.rs";

  const coreLimitsSrc = getRsFile(path.join(ROOT, ...coreLimitsRel.split("/"))).raw;
  const shellLimitsSrc = getRsFile(path.join(ROOT, ...shellLimitsRel.split("/"))).raw;
  const codeToolsSrc = getRsFile(path.join(ROOT, ...codeToolsRel.split("/"))).raw;
  const shellToolsSrc = getRsFile(path.join(ROOT, ...shellToolsRel.split("/"))).raw;
  const appRegistrySrc = getRsFile(path.join(ROOT, ...appRegistryRel.split("/"))).raw;

  const defaultInlineMaxBytes = parseRustConstInt(coreLimitsSrc, "DEFAULT_INLINE_MAX_BYTES", coreLimitsRel);

  const defaultPluginPreviewBytes = parseRustConstInt(
    shellLimitsSrc,
    "DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES",
    shellLimitsRel
  );
  const maxCompactScreenBytes = parseRustConstInt(shellLimitsSrc, "MAX_COMPACT_SCREEN_BYTES", shellLimitsRel);

  if (
    defaultInlineMaxBytes !== null &&
    maxCompactScreenBytes !== null &&
    defaultInlineMaxBytes !== maxCompactScreenBytes
  ) {
    addError(
      "SSOT_LIMIT_MISMATCH",
      `${coreLimitsRel} DEFAULT_INLINE_MAX_BYTES (${defaultInlineMaxBytes}) != ${shellLimitsRel} MAX_COMPACT_SCREEN_BYTES (${maxCompactScreenBytes})`,
      "Keep code and shell inline screen caps synchronized."
    );
  }

  const codeSpecsMatch = codeToolsSrc.match(/pub\s+const\s+TOOL_SPECS:\s*&\[ToolSpec\]\s*=\s*&\[([\s\S]*?)\];/);
  const codeTools = codeSpecsMatch
    ? [...codeSpecsMatch[1].matchAll(/\bname:\s*"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  const codeWriteTools = [];
  if (codeSpecsMatch) {
    for (const m of codeSpecsMatch[1].matchAll(/ToolSpec\s*\{([\s\S]*?)\}/g)) {
      const nameM = m[1].match(/\bname:\s*"([a-z0-9_]+)"/);
      const roM = m[1].match(/\bread_only:\s*(true|false)\b/);
      if (nameM && roM && roM[1] === "false") {
        codeWriteTools.push(nameM[1]);
      }
    }
  }
  if (codeTools.length === 0 || codeWriteTools.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse TOOL_SPECS tool names/read_only flags from ${codeToolsRel}`,
      `Keep pub const TOOL_SPECS in ${codeToolsRel} or update scripts/check-hygiene.mjs.`
    );
  }

  const ipcCodeSpecsMatch = codeToolsSrc.match(
    /pub\s+const\s+IPC_ONLY_CODE_TOOL_SPECS:\s*&\[IpcCodeToolSpec\]\s*=\s*&\[([\s\S]*?)\];/
  );
  const ipcOnlyCodeTools = ipcCodeSpecsMatch
    ? [...ipcCodeSpecsMatch[1].matchAll(/\bname:\s*"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  if (ipcOnlyCodeTools.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse IPC_ONLY_CODE_TOOL_SPECS tool names from ${codeToolsRel}`,
      `Keep pub const IPC_ONLY_CODE_TOOL_SPECS in ${codeToolsRel} or update scripts/check-hygiene.mjs.`
    );
  }

  const shellNamesMatch = shellToolsSrc.match(
    /pub\s+const\s+TOOL_NAMES:\s*\[&str;\s*\d+\]\s*=\s*\[([\s\S]*?)\];/
  );
  const shellTools = shellNamesMatch
    ? [...shellNamesMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  const shellReadOnlyMatch = shellToolsSrc.match(
    /pub\s+const\s+READ_ONLY_TOOLS:\s*\[&str;\s*\d+\]\s*=\s*\[([\s\S]*?)\];/
  );
  const shellReadOnlyTools = shellReadOnlyMatch
    ? [...shellReadOnlyMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  const shellReadOnlySet = new Set(shellReadOnlyTools);
  const shellWriteTools = shellTools.filter((name) => !shellReadOnlySet.has(name));
  if (shellTools.length === 0 || shellReadOnlyTools.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse TOOL_NAMES / READ_ONLY_TOOLS from ${shellToolsRel}`,
      `Keep pub const TOOL_NAMES and READ_ONLY_TOOLS in ${shellToolsRel} or update scripts/check-hygiene.mjs.`
    );
  }

  const appEditMatch = appRegistrySrc.match(
    /\bconst\s+EDIT_TOOLS:\s*&\[&str\]\s*=\s*&\[([\s\S]*?)\];/
  );
  const appEditTools = appEditMatch
    ? [...appEditMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  if (appEditTools.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse EDIT_TOOLS from ${appRegistryRel}`,
      `Keep const EDIT_TOOLS in ${appRegistryRel} or update scripts/check-hygiene.mjs.`
    );
  }

  const codeEagerMatch = appRegistrySrc.match(/let\s+code\s*=\s*TOOL_SPECS[\s\S]*?default_eager:\s*([\s\S]*?)\n\s*\}\);/);
  const codeEager = codeEagerMatch
    ? [...codeEagerMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  const shellEagerMatch = appRegistrySrc.match(/let\s+shell\s*=\s*TOOL_NAMES[\s\S]*?default_eager:\s*([\s\S]*?)\n\s*\}\);/);
  const shellEager = shellEagerMatch
    ? [...shellEagerMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  if (codeEager.length === 0 || shellEager.length === 0) {
    addError(
      "SSOT_EAGER_PARSE",
      `Could not parse default_eager code/shell tool sets from ${appRegistryRel}`,
      `Keep default_eager declarations in ${appRegistryRel} or update scripts/check-hygiene.mjs.`
    );
  }

  const defaultUnifiedShellTools = parseRustStringSlice(
    appRegistrySrc,
    "DEFAULT_UNIFIED_SHELL_TOOLS",
    appRegistryRel
  );
  if (!defaultUnifiedShellTools || defaultUnifiedShellTools.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse DEFAULT_UNIFIED_SHELL_TOOLS from ${appRegistryRel}`,
      `Keep pub const DEFAULT_UNIFIED_SHELL_TOOLS in ${appRegistryRel} or update scripts/check-hygiene.mjs.`
    );
  }

  const analyzeActionMatch = stripRustLex(codeToolsSrc, { maskStrings: false }).match(
    /fn\s+build_analyze_definition\b[\s\S]*?\(\s*"action"\s*,\s*s_enum\s*\(\s*&\[([\s\S]*?)\]/
  );
  const analyzeActions = analyzeActionMatch
    ? [...analyzeActionMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  if (analyzeActions.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse analyze action enum from ${codeToolsRel}`,
      `Keep build_analyze_definition "action" s_enum(&[...]) in ${codeToolsRel} or update scripts/check-hygiene.mjs.`
    );
  }

  return {
    defaultInlineMaxBytes,
    defaultPluginPreviewBytes,
    codeTools,
    codeWriteTools,
    ipcOnlyCodeTools,
    analyzeActions,
    shellTools,
    shellWriteTools,
    appEditTools,
    defaultUnifiedShellTools: defaultUnifiedShellTools ?? [],
    codeEager,
    shellEager,
  };
}

function parseRustStringSlice(src, name, fileRel) {
  const re = new RegExp(`pub\\s+const\\s+${name}:\\s*&\\[&str\\]\\s*=\\s*&\\[([\\s\\S]*?)\\];`);
  const m = src.match(re);
  if (!m) return null;
  return [...m[1].matchAll(/"([A-Za-z0-9_]+)"/g)].map((x) => x[1]);
}

export function checkCliOnlyToolsLockstep(ipcOnlyCodeTools, psCliOnlyTools) {
  const expected = [...ipcOnlyCodeTools, "doctor", "port_listeners", "file_locks"];
  const diff = diffSets(psCliOnlyTools, expected);
  if (diff.ok) return [];
  return [
    {
      rule: "SYNC_CLI_ONLY_DRIFT",
      location: `scripts/sync-plugin.ps1 $CliOnlyTools disagrees with Rust SSOT (${formatSetDiff(diff)})`,
      fix: "Align $CliOnlyTools in scripts/sync-plugin.ps1 with crates/agyrs-mcp/src/tools.rs IPC_ONLY_CODE_TOOL_SPECS + diagnostics.",
    },
  ];
}

export function checkReadOnlyAndEditToolsLockstep(
  codeWriteTools,
  shellWriteTools,
  appEditTools,
  psReadOnlyDeniedTools
) {
  const issues = [];
  const editDiff = diffSets(appEditTools, codeWriteTools);
  if (!editDiff.ok) {
    issues.push({
      rule: "EDIT_TOOLS_DRIFT",
      location: `crates/agyrs-app/src/registry.rs EDIT_TOOLS disagrees with TOOL_SPECS read_only == false (${formatSetDiff(editDiff)})`,
      fix: "Align EDIT_TOOLS in crates/agyrs-app/src/registry.rs with every read_only == false tool in crates/agyrs-mcp/src/tools.rs TOOL_SPECS.",
    });
  }
  const expectedDenied = [...codeWriteTools, ...shellWriteTools];
  const deniedDiff = diffSets(psReadOnlyDeniedTools, expectedDenied);
  if (!deniedDiff.ok) {
    issues.push({
      rule: "SYNC_READ_ONLY_DRIFT",
      location: `scripts/sync-plugin.ps1 $ReadOnlyDeniedTools disagrees with Rust write tools (${formatSetDiff(deniedDiff)})`,
      fix: "Align $ReadOnlyDeniedTools in scripts/sync-plugin.ps1 with TOOL_SPECS (read_only == false) + shell write tools.",
    });
  }
  return issues;
}

function splitTopLevelRustMatchArms(matchBlock) {
  const inner = matchBlock.slice(1, -1);
  const arms = [];
  let i = 0;
  const n = inner.length;
  while (i < n) {
    while (i < n && /[\s,]/.test(inner[i])) i += 1;
    if (i >= n) break;
    const patStart = i;
    let paren = 0;
    let bracket = 0;
    let brace = 0;
    let arrowIdx = -1;
    while (i < n) {
      const litEnd = findRustLiteralEnd(inner, i);
      if (litEnd !== -1) {
        i = litEnd;
        continue;
      }
      const ch = inner[i];
      if (ch === "(") paren += 1;
      else if (ch === ")") paren -= 1;
      else if (ch === "[") bracket += 1;
      else if (ch === "]") bracket -= 1;
      else if (ch === "{") brace += 1;
      else if (ch === "}") brace -= 1;
      else if (paren === 0 && bracket === 0 && brace === 0 && ch === "=" && inner[i + 1] === ">") {
        arrowIdx = i;
        break;
      }
      i += 1;
    }
    if (arrowIdx === -1) break;
    const pattern = inner.slice(patStart, arrowIdx).trim();
    i = arrowIdx + 2;
    while (i < n && /\s/.test(inner[i])) i += 1;
    const bodyStart = i;
    if (inner[i] === "{") {
      const block = extractBalancedBraceBlock(inner, i);
      if (!block) break;
      arms.push({ pattern, body: block });
      i += block.length;
    } else {
      paren = 0;
      bracket = 0;
      brace = 0;
      while (i < n) {
        const litEnd = findRustLiteralEnd(inner, i);
        if (litEnd !== -1) {
          i = litEnd;
          continue;
        }
        const ch = inner[i];
        if (ch === "(") paren += 1;
        else if (ch === ")") paren -= 1;
        else if (ch === "[") bracket += 1;
        else if (ch === "]") bracket -= 1;
        else if (ch === "{") brace += 1;
        else if (ch === "}") {
          brace -= 1;
          if (paren === 0 && bracket === 0 && brace === 0) {
            const tail = inner.slice(i + 1).trimStart();
            if (!tail.startsWith(".") && !tail.startsWith("?") && !tail.startsWith(",") && !tail.startsWith(";")) {
              i += 1;
              break;
            }
          }
        } else if (paren === 0 && bracket === 0 && brace === 0 && ch === ",") {
          break;
        }
        i += 1;
      }
      arms.push({ pattern, body: inner.slice(bodyStart, i).trim() });
    }
  }
  return arms;
}

export function checkWorkspaceRootsLockstep(protocolSrc, toolsSrc, sessionSrc = null) {
  const issues = [];
  const protoProd = stripRustLex(
    extractProdEntries(protocolSrc ?? "").map((e) => e.rawLine).join("\n"),
    { maskStrings: false }
  );
  const fnMatch = protoProd.match(/\bpub\s+fn\s+tool_needs_workspace_roots\b[^{]*\{/);
  const fnBlock = fnMatch
    ? extractBalancedBraceBlock(protoProd, fnMatch.index + fnMatch[0].length - 1)
    : null;
  if (!fnBlock) {
    issues.push({
      rule: "WORKSPACE_ROOTS_LOCKSTEP",
      location: "crates/agyrs-mcp/src/protocol.rs missing `pub fn tool_needs_workspace_roots`",
      fix: "Expose `pub fn tool_needs_workspace_roots(name: &str, args: &Map<String, Value>) -> bool` in crates/agyrs-mcp/src/protocol.rs.",
    });
    return issues;
  }

  const directDeclMatch = fnBlock.match(/matches!\s*\(\s*name\s*,([\s\S]*?)\)/);
  const declaredDirect = directDeclMatch
    ? [...directDeclMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  const analyzeDeclMatch = fnBlock.match(/Some\s*\(([\s\S]*?)\)/);
  const declaredAnalyze = analyzeDeclMatch
    ? [...analyzeDeclMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];

  const toolsProd = stripRustLex(
    extractProdEntries(toolsSrc ?? "").map((e) => e.rawLine).join("\n"),
    { maskStrings: false }
  );
  const dispatchMatch = toolsProd.match(/\bfn\s+dispatch_tool\b[^{]*\{/);
  const dispatchBlock = dispatchMatch
    ? extractBalancedBraceBlock(toolsProd, dispatchMatch.index + dispatchMatch[0].length - 1)
    : null;
  const matchName = dispatchBlock?.match(/\bmatch\s+name\s*\{/);
  const matchNameBlock = matchName
    ? extractBalancedBraceBlock(dispatchBlock, matchName.index + matchName[0].length - 1)
    : null;
  if (!matchNameBlock) {
    issues.push({
      rule: "WORKSPACE_ROOTS_LOCKSTEP",
      location: "crates/agyrs-mcp/src/tools.rs missing `dispatch_tool` `match name { ... }` block",
      fix: "Keep `dispatch_tool` name dispatch in crates/agyrs-mcp/src/tools.rs or update scripts/check-hygiene.mjs.",
    });
    return issues;
  }

  const consumesRootsRe = /\bclient_workspace_roots\b|\bctx\.call(?![.\w])/;
  const consumedDirect = [];
  const consumedAnalyze = [];
  for (const arm of splitTopLevelRustMatchArms(matchNameBlock)) {
    const names = [...arm.pattern.matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1]);
    if (names.includes("analyze")) {
      const innerMatch = arm.body.match(/\bmatch\s+args\.get\("action"\)[\s\S]*?\{/);
      const innerBlock = innerMatch
        ? extractBalancedBraceBlock(arm.body, innerMatch.index + innerMatch[0].length - 1)
        : null;
      if (innerBlock) {
        for (const subArm of splitTopLevelRustMatchArms(innerBlock)) {
          if (consumesRootsRe.test(subArm.body)) {
            for (const m of subArm.pattern.matchAll(/"([a-z0-9_]+)"/g)) {
              consumedAnalyze.push(m[1]);
            }
          }
        }
      }
    } else if (consumesRootsRe.test(arm.body)) {
      consumedDirect.push(...names);
    }
  }

  const directDiff = diffSets(declaredDirect, consumedDirect);
  if (!directDiff.ok) {
    issues.push({
      rule: "WORKSPACE_ROOTS_LOCKSTEP",
      location: `crates/agyrs-mcp/src/protocol.rs tool_needs_workspace_roots disagrees with dispatch_tool root consumers (${formatSetDiff(directDiff)})`,
      fix: "Keep tool_needs_workspace_roots in crates/agyrs-mcp/src/protocol.rs aligned with every tool in dispatch_tool that consumes client_workspace_roots / ctx.call.",
    });
  }
  const analyzeDiff = diffSets(declaredAnalyze, consumedAnalyze);
  if (!analyzeDiff.ok) {
    issues.push({
      rule: "WORKSPACE_ROOTS_LOCKSTEP",
      location: `crates/agyrs-mcp/src/protocol.rs tool_needs_workspace_roots analyze actions disagree with dispatch_tool (${formatSetDiff(analyzeDiff)})`,
      fix: "Keep analyze action list in tool_needs_workspace_roots aligned with dispatch_tool.",
    });
  }

  if (sessionSrc !== null) {
    const sessionProd = stripRustLex(
      extractProdEntries(sessionSrc).map((e) => e.rawLine).join("\n"),
      { maskStrings: false }
    );
    if (!/\btool_needs_workspace_roots\s*\(/.test(sessionProd)) {
      issues.push({
        rule: "WORKSPACE_ROOTS_LOCKSTEP",
        location: "crates/agyrs-app/src/session.rs does not delegate workspace-roots check to agyrs_mcp::protocol::tool_needs_workspace_roots",
        fix: "Call agyrs_mcp::protocol::tool_needs_workspace_roots(entry.name, &args) in crates/agyrs-app/src/session.rs instead of duplicating the tool list.",
      });
    }
  }
  return issues;
}

function escapeRegExp(text) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function extractBalancedBraceBlock(src, openBraceIdx) {
  const n = src.length;
  if (openBraceIdx < 0 || openBraceIdx >= n || src[openBraceIdx] !== "{") return null;
  let depth = 0;
  let i = openBraceIdx;
  while (i < n) {
    const litEnd = findRustLiteralEnd(src, i);
    if (litEnd !== -1) {
      i = litEnd;
      continue;
    }
    if (src[i] === "{") {
      depth += 1;
    } else if (src[i] === "}") {
      depth -= 1;
      if (depth === 0) {
        return src.slice(openBraceIdx, i + 1);
      }
    }
    i += 1;
  }
  return null;
}

export function checkAnalyzeActionLockstep(analyzeActions, ruleEntries, registrySrc, sessionHelpersSrc) {
  const issues = [];
  if (!Array.isArray(analyzeActions) || analyzeActions.length === 0) {
    issues.push({
      rule: "ANALYZE_ACTION_LOCKSTEP",
      location: "crates/agyrs-mcp/src/tools.rs analyze action list is empty",
      fix: "Populate build_analyze_definition \"action\" s_enum(&[...]) in crates/agyrs-mcp/src/tools.rs.",
    });
    return issues;
  }

  const legacyCliHintRe =
    /`?\bagyrs\s+(?:[a-z0-9_-]+\|)*(?:diagnostics|semantic-refs|diff-impact|dep-graph|affected-tests|refs|repo-map|pack)\b/i;

  for (const entry of ruleEntries ?? []) {
    const rel = entry?.rel ?? "<rule>";
    const text = entry?.text ?? "";
    const analyzeScopes = [...text.matchAll(/`?analyze`?\s*\(([^)]+)\)/g)].map((m) => m[1]);
    const analyzeScopeText = analyzeScopes.join("\n");

    for (const action of analyzeActions) {
      const escaped = escapeRegExp(action);
      const inScope = analyzeScopeText
        ? new RegExp(`\\b${escaped}\\b`).test(analyzeScopeText)
        : false;
      const inBackticks = new RegExp(`\`${escaped}\``).test(text);
      if (!inScope && !inBackticks) {
        issues.push({
          rule: "ANALYZE_ACTION_LOCKSTEP",
          location: `${rel} does not list analyze action '${action}'`,
          fix: `List '${action}' under the \`analyze\` action summary in ${rel}.`,
        });
      }
    }

    const lines = splitFileLines(text);
    for (let i = 0; i < lines.length; i += 1) {
      if (legacyCliHintRe.test(lines[i])) {
        issues.push({
          rule: "ANALYZE_ACTION_LOCKSTEP",
          location: `${rel}:${i + 1}: ${lines[i].trim()}`,
          fix: `Route analyze actions through MCP \`analyze\` in ${rel} instead of telling callers to run CLI diagnostics/semantic-refs.`,
        });
      }
    }
  }

  const registryProd = stripRustLex(
    extractProdEntries(registrySrc ?? "").map((e) => e.rawLine).join("\n"),
    { maskStrings: false }
  );
  const movedMatch = registryProd.match(
    /\blet\s+moved\s*=\s*match\b[^{]*\{|\bmatch\s+normalized\.as_str\(\)\s*\{/
  );
  const movedBlock = movedMatch
    ? extractBalancedBraceBlock(registryProd, movedMatch.index + movedMatch[0].length - 1)
    : null;
  if (!movedBlock) {
    issues.push({
      rule: "ANALYZE_ACTION_LOCKSTEP",
      location: "crates/agyrs-app/src/registry.rs missing MovedHint match block",
      fix: "Keep `let moved = match normalized.as_str() { ... }` in crates/agyrs-app/src/registry.rs.",
    });
  } else {
    const analyzeKeyToAction = new Map();
    const cliOnlyKeys = new Set();
    const cliOnlyCliNames = new Set();
    const armRe =
      /((?:"[a-z0-9_-]+"(?:\s*\|\s*"[a-z0-9_-]+")*))\s*=>\s*(?:Some\(\s*)?MovedHint::(Analyze|CliOnly)\s*\{([^}]*)\}(?:\s*\))?/g;
    for (const m of movedBlock.matchAll(armRe)) {
      const keys = [...m[1].matchAll(/"([a-z0-9_-]+)"/g)].map((k) => k[1]);
      const kind = m[2];
      const fields = m[3];
      if (kind === "Analyze") {
        const actionName = fields.match(/\baction\s*:\s*"([a-z0-9_]+)"/)?.[1] ?? null;
        for (const key of keys) {
          analyzeKeyToAction.set(key, actionName);
        }
      } else {
        const cliName = fields.match(/\bcli\s*:\s*"([a-z0-9_-]+)"/)?.[1] ?? null;
        for (const key of keys) {
          cliOnlyKeys.add(key);
        }
        if (cliName) {
          cliOnlyCliNames.add(cliName.replace(/-/g, "_"));
        }
      }
    }

    for (const action of analyzeActions) {
      if (cliOnlyKeys.has(action) || cliOnlyCliNames.has(action)) {
        issues.push({
          rule: "ANALYZE_ACTION_LOCKSTEP",
          location: `crates/agyrs-app/src/registry.rs maps analyze action '${action}' to MovedHint::CliOnly`,
          fix: `Map '${action}' to MovedHint::Analyze { ..., action: "${action}" } in crates/agyrs-app/src/registry.rs instead of MovedHint::CliOnly.`,
        });
      } else if (!analyzeKeyToAction.has(action)) {
        issues.push({
          rule: "ANALYZE_ACTION_LOCKSTEP",
          location: `crates/agyrs-app/src/registry.rs is missing MovedHint::Analyze mapping for '${action}'`,
          fix: `Add "${action}" => Some(MovedHint::Analyze { ..., action: "${action}" }) in crates/agyrs-app/src/registry.rs.`,
        });
      } else if (analyzeKeyToAction.get(action) !== action) {
        issues.push({
          rule: "ANALYZE_ACTION_LOCKSTEP",
          location: `crates/agyrs-app/src/registry.rs maps '${action}' to MovedHint::Analyze action '${analyzeKeyToAction.get(action)}' (expected '${action}')`,
          fix: `Set action: "${action}" in MovedHint::Analyze for '${action}' in crates/agyrs-app/src/registry.rs.`,
        });
      }
    }
  }

  const sessionProd = stripRustLex(
    extractProdEntries(sessionHelpersSrc ?? "").map((e) => e.rawLine).join("\n"),
    { maskStrings: false }
  );
  const fnMatch = sessionProd.match(/\bfn\s+format_unknown_tool_error\b[^{]*\{/);
  const fnBody = fnMatch
    ? extractBalancedBraceBlock(sessionProd, fnMatch.index + fnMatch[0].length - 1)
    : null;
  if (!fnBody) {
    issues.push({
      rule: "ANALYZE_ACTION_LOCKSTEP",
      location: "crates/agyrs-app/src/session_helpers.rs missing fn format_unknown_tool_error",
      fix: "Keep fn format_unknown_tool_error in crates/agyrs-app/src/session_helpers.rs with MCP `analyze` hints.",
    });
  } else {
    for (const action of analyzeActions) {
      const escaped = escapeRegExp(action);
      const hintRe = new RegExp(
        `MCP\\s+\`?analyze\`?\\s+with\\s+action\\s+(?:'${escaped}'|\`${escaped}\`)`
      );
      if (!hintRe.test(fnBody)) {
        issues.push({
          rule: "ANALYZE_ACTION_LOCKSTEP",
          location: `crates/agyrs-app/src/session_helpers.rs format_unknown_tool_error is missing MCP analyze hint for '${action}'`,
          fix: `Include "MCP \`analyze\` with action '${action}'" in format_unknown_tool_error in crates/agyrs-app/src/session_helpers.rs.`,
        });
      }
    }
  }

  return issues;
}

export function checkAppBoolEnvLockstep(envFlagsSrc, prodSources) {
  const issues = [];
  const appVars = parseRustStringSlice(envFlagsSrc, "APP_BOOL_ENV_VARS", "crates/agyrs-core/src/env_flags.rs");
  const shellVars = parseRustStringSlice(envFlagsSrc, "SHELL_BOOL_ENV_VARS", "crates/agyrs-core/src/env_flags.rs");
  if (!appVars || appVars.length === 0 || !shellVars || shellVars.length === 0) {
    issues.push({
      rule: "APP_BOOL_ENV_LOCKSTEP",
      location: "crates/agyrs-core/src/env_flags.rs APP_BOOL_ENV_VARS / SHELL_BOOL_ENV_VARS parsed empty",
      fix: "Keep APP_BOOL_ENV_VARS and SHELL_BOOL_ENV_VARS populated in crates/agyrs-core/src/env_flags.rs.",
    });
    return issues;
  }

  const allRegistered = new Set([...appVars, ...shellVars]);
  const constMap = new Map();
  for (const { text } of prodSources) {
    for (const m of text.matchAll(/\b(?:pub(?:\(crate\))?\s+)?const\s+([A-Z][A-Z0-9_]*)\s*:\s*&str\s*=\s*"(AGYRS_[A-Z0-9_]+)"/g)) {
      constMap.set(m[1], m[2]);
    }
  }

  for (const { rel, text } of prodSources) {
    if (
      rel === "crates/agyrs-core/src/env_flags.rs" ||
      rel.startsWith("crates/agyrs-shell/")
    ) {
      continue;
    }
    const callRe = /\b(?:parse_env_bool|read_optional_env_bool|env_var_is_truthy)\s*\(\s*(?:"(AGYRS_[A-Z0-9_]+)"|([A-Z][A-Z0-9_]*))/g;
    for (const m of text.matchAll(callRe)) {
      const envName = m[1] ?? constMap.get(m[2]);
      if (envName && envName !== "AGYRS_STABLE_PREFIX_ONLY" && !allRegistered.has(envName)) {
        issues.push({
          rule: "APP_BOOL_ENV_LOCKSTEP",
          location: `${rel} reads unregistered bool env '${envName}'`,
          fix: `Register '${envName}' in APP_BOOL_ENV_VARS (crates/agyrs-core/src/env_flags.rs) so Options::parse validates it fail-closed.`,
        });
      }
    }
  }

  for (const envName of appVars) {
    const appearsOutsideEnvFlags = prodSources.some(
      ({ rel, text }) => rel !== "crates/agyrs-core/src/env_flags.rs" && text.includes(`"${envName}"`)
    );
    if (!appearsOutsideEnvFlags) {
      issues.push({
        rule: "APP_BOOL_ENV_LOCKSTEP",
        location: `crates/agyrs-core/src/env_flags.rs APP_BOOL_ENV_VARS lists unreferenced '${envName}'`,
        fix: `Remove dead '${envName}' from APP_BOOL_ENV_VARS or reference it from production code.`,
      });
    }
  }
  return issues;
}

function stripLeadingRustAttrs(stmt) {
  let text = stmt.trim();
  while (text.startsWith("#[") || text.startsWith("#![")) {
    let i = text.startsWith("#![") ? 3 : 2;
    let depth = 1;
    while (i < text.length && depth > 0) {
      if (text[i] === "[") depth++;
      else if (text[i] === "]") depth--;
      i++;
    }
    if (depth !== 0) break;
    text = text.slice(i).trim();
  }
  return text;
}

function extractPubUseLeaves(stmt) {
  const m = stmt.match(/\bpub\s+use\s+([\s\S]*);$/);
  if (!m) return [];
  const out = [];
  function parseTree(node) {
    const s = node.trim();
    const brace = s.indexOf("{");
    if (brace === -1) {
      for (const seg of s.split(",")) {
        const t = seg.trim();
        if (!t || t === "self" || t === "*") continue;
        const asMatch = t.match(/\bas\s+([A-Za-z_][A-Za-z0-9_]*)$/);
        if (asMatch) {
          out.push(asMatch[1]);
        } else {
          const tail = t.split("::").pop().trim();
          if (tail && tail !== "self" && tail !== "*") out.push(tail);
        }
      }
      return;
    }
    let depth = 1;
    let i = brace + 1;
    while (i < s.length && depth > 0) {
      if (s[i] === "{") depth++;
      else if (s[i] === "}") depth--;
      i++;
    }
    const inner = s.slice(brace + 1, i - 1);
    for (const part of splitTopLevelCommas(inner)) {
      parseTree(part);
    }
  }
  parseTree(m[1].trim());
  return out;
}

function braceDelta(str) {
  let delta = 0;
  for (const ch of str) {
    if (ch === "{") delta++;
    else if (ch === "}") delta--;
  }
  return delta;
}

function collectTopLevelLibExports(libText, preEntries = null) {
  const prodEntries = preEntries ?? extractProdEntries(libText);
  const exports = [];
  let depth = 0;
  let stmt = "";
  let stmtLine = 1;

  for (const { lineNo, codeLine } of prodEntries) {
    const trimmed = codeLine.trim();
    if (!stmt && trimmed) stmtLine = lineNo;
    depth += braceDelta(codeLine);
    if (trimmed) {
      stmt += (stmt ? " " : "") + trimmed;
    }
    if (depth === 0 && stmt) {
      const clean = stripLeadingRustAttrs(stmt);
      if (/^pub\s+use\b/.test(clean) && clean.endsWith(";")) {
        for (const sym of extractPubUseLeaves(clean)) {
          exports.push({ sym, kind: "pub use", lineNo: stmtLine });
        }
      } else {
        const fnMatch = clean.match(/^pub\s+(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)/);
        const constMatch = clean.match(/^pub\s+const\s+([A-Za-z_][A-Za-z0-9_]*)/);
        const typeMatch = clean.match(/^pub\s+(?:struct|enum|trait|type)\s+([A-Za-z_][A-Za-z0-9_]*)/);
        if (fnMatch) {
          exports.push({ sym: fnMatch[1], kind: "pub fn", lineNo: stmtLine });
        } else if (constMatch) {
          exports.push({ sym: constMatch[1], kind: "pub const", lineNo: stmtLine });
        } else if (typeMatch) {
          exports.push({ sym: typeMatch[1], kind: "pub type", lineNo: stmtLine });
        }
      }
      if (stmt.endsWith(";") || stmt.endsWith("}") || !/^(?:pub|use|async|unsafe|fn|const|struct|enum|trait|type|#)/.test(stmt)) {
        stmt = "";
      }
    }
  }
  return exports;
}

function extractPubDeclSigs(prodCode) {
  const sigs = [];
  const lines = prodCode.split("\n");
  let depth = 0;
  let implCtx = null;
  let i = 0;
  while (i < lines.length) {
    const l = lines[i].trim();
    if (!l) {
      i++;
      continue;
    }

    if (depth === 0 && /^impl\b/.test(l)) {
      let buf = l;
      let j = i;
      while (j + 1 < lines.length && !buf.includes("{") && !buf.includes(";")) {
        j++;
        buf += " " + lines[j].trim();
        if (buf.length > 1500) break;
      }
      const braceIdx = buf.indexOf("{");
      if (braceIdx !== -1 && !buf.slice(0, braceIdx).includes(";")) {
        const header = buf.slice(0, braceIdx).trim();
        const dDelta = braceDelta(buf);
        if (dDelta > 0) {
          depth += dDelta;
          implCtx = { header, braceDepth: depth };
        }
        i = j + 1;
        continue;
      }
    }

    const inImplTop = implCtx !== null && depth === implCtx.braceDepth;
    const isPubBlock = depth === 0 && /^pub\s+(?:struct|enum|trait)\b/.test(l);
    const isPubItem =
      (depth === 0 || inImplTop) &&
      /^pub\s+(?:(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn|const|type)\b/.test(l);

    if (isPubBlock) {
      let buf = l;
      let j = i;
      let bDepth = braceDelta(buf);
      let sawBrace = buf.includes("{");
      while (j + 1 < lines.length && !(sawBrace ? bDepth === 0 : buf.includes(";"))) {
        j++;
        const nextLine = lines[j].trim();
        buf += " " + nextLine;
        bDepth += braceDelta(nextLine);
        if (nextLine.includes("{")) sawBrace = true;
        if (buf.length > 4000) break;
      }
      sigs.push(buf);
      i = j + 1;
      continue;
    }

    if (isPubItem) {
      let buf = l;
      let j = i;
      const isFn = /^pub\s+(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn\b/.test(l);
      let dDelta = braceDelta(buf);
      while (
        j + 1 < lines.length &&
        !buf.includes(";") &&
        !(isFn && buf.includes("{")) &&
        dDelta >= 0
      ) {
        j++;
        const nextLine = lines[j].trim();
        buf += " " + nextLine;
        dDelta += braceDelta(nextLine);
        if (buf.length > 1500) break;
      }
      sigs.push(inImplTop ? `${implCtx.header} ${buf}` : buf);
      depth = Math.max(0, depth + dDelta);
      if (implCtx && depth < implCtx.braceDepth) implCtx = null;
      i = j + 1;
      continue;
    }

    for (const ch of l) {
      if (ch === "{") depth++;
      else if (ch === "}") {
        depth = Math.max(0, depth - 1);
        if (implCtx && depth < implCtx.braceDepth) implCtx = null;
      }
    }
    i++;
  }
  return sigs;
}

/**
 * Flags top-level `lib.rs` `pub use`, `pub fn`, `pub const`, and `pub struct/enum/trait/type`
 * items that have zero references across other workspace crates, own integration tests/binaries,
 * repo scripts, or reachable public signatures.
 */
export function checkWorkspaceLibPubExports(crateFiles, extraConsumerTexts = []) {
  const issues = [];
  const byCrate = new Map();
  for (const file of crateFiles) {
    if (!byCrate.has(file.crateName)) byCrate.set(file.crateName, []);
    byCrate.get(file.crateName).push(file);
  }
  const extraJoined = extraConsumerTexts.join("\n");
  const isPascal = (s) => /^[A-Z][A-Za-z0-9_]*$/.test(s) && /[a-z]/.test(s);

  for (const [crateName, files] of byCrate) {
    const libFile = files.find((f) => f.rel.endsWith("/src/lib.rs"));
    if (!libFile) continue;
    const exports = collectTopLevelLibExports(libFile.text, libFile.prodEntries ?? null);
    if (exports.length === 0) continue;

    const consumerChunks = extraJoined ? [extraJoined] : [];
    const cratePubSigTokenSets = [];
    for (const [otherCrate, otherFiles] of byCrate) {
      for (const f of otherFiles) {
        const isOwnConsumer =
          f.rel.includes("/tests/") ||
          f.rel.endsWith("/src/main.rs") ||
          f.rel.includes("/src/bin/");
        if (otherCrate !== crateName || isOwnConsumer) {
          consumerChunks.push(f.text);
        } else if (f.rel.includes("/src/") && !isTestOnlyRs(f.rel, `crates/${crateName}/src`)) {
          const prodCode = f.prodCode ?? extractProdEntries(f.text).map((e) => e.codeLine).join("\n");
          for (const sig of extractPubDeclSigs(prodCode)) {
            cratePubSigTokenSets.push(new Set(sig.match(/[A-Za-z0-9_]+/g) ?? []));
          }
        }
      }
    }
    const consumerTokens = new Set(consumerChunks.join("\n").match(/[A-Za-z0-9_]+/g) ?? []);
    const used = new Set();
    for (const { sym } of exports) {
      if (consumerTokens.has(sym)) used.add(sym);
    }

    const typeCandidates = exports.filter((e) => isPascal(e.sym) && !used.has(e.sym));
    let changed = true;
    while (changed) {
      changed = false;
      for (const { sym } of typeCandidates) {
        if (used.has(sym)) continue;
        const reachable = cratePubSigTokenSets.some((tokens) => {
          if (!tokens.has(sym)) return false;
          for (const u of used) {
            if (tokens.has(u)) return true;
          }
          return false;
        });
        if (reachable) {
          used.add(sym);
          changed = true;
        }
      }
    }

    const reported = new Set();
    for (const { sym, kind, lineNo } of exports) {
      if (used.has(sym) || reported.has(sym)) continue;
      reported.add(sym);
      issues.push({
        rule: "UNUSED_LIB_PUB_EXPORT",
        location: `${libFile.rel}:${lineNo} exports unused public item '${sym}' (${kind})`,
        fix: `Narrow '${sym}' to pub(crate) / private (or #[cfg(test)]) if only used internally, or remove dead code.`,
      });
    }
  }
  return issues;
}

function checkReachableExitsAndProvenance(ssot) {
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
      ["TEMPLATE_LIMIT_DRIFT", "AGYRS_MAX_INLINE_BYTES", ssot.defaultInlineMaxBytes !== null ? String(ssot.defaultInlineMaxBytes) : null, "SSOT"],
      ["TEMPLATE_LIMIT_DRIFT", "AGYRS_SHELL_DEFAULT_PREVIEW_BYTES", ssot.defaultPluginPreviewBytes !== null ? String(ssot.defaultPluginPreviewBytes) : null, "SSOT"],
      ["TEMPLATE_SCRUB_ENV_DRIFT", "AGYRS_SHELL_SCRUB_ENV", "0", "expected"],
      ["TEMPLATE_REDACT_OUTPUT_DRIFT", "AGYRS_SHELL_REDACT_OUTPUT", "1", "expected"],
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
        checkReadOnlyAndEditToolsLockstep(
          ssot.codeWriteTools,
          ssot.shellWriteTools,
          ssot.appEditTools,
          psReadOnlyDenied
        )
      );
    }

    if (ssot.defaultPluginPreviewBytes !== null) {
      const expectedPreview = String(ssot.defaultPluginPreviewBytes);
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
        ["legacy-inline hint", /legacy AGYRS_MAX_INLINE_BYTES=[^\n]*\(default is now (\d+)\)/, String(ssot.defaultInlineMaxBytes)],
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
    if (!syncRaw.includes('$envMap["AGYRS_SHELL_REDACT_OUTPUT"] = "1"')) {
      addError(
        "SYNC_REDACT_OUTPUT_DRIFT",
        'scripts/sync-plugin.ps1 must set AGYRS_SHELL_REDACT_OUTPUT="1" by default',
        'Set $envMap["AGYRS_SHELL_REDACT_OUTPUT"] = "1" in scripts/sync-plugin.ps1.'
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

// ---------------------------------------------------------------------------
// 6. Orphan docs/scripts and stale doc patterns
// ---------------------------------------------------------------------------
export function checkOrphanDocsAndSpecs(rootDir, indexCorpus, agentsText = indexCorpus) {
  const issues = [];
  for (const dirName of ["docs", "specs"]) {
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

function checkDocDriftAndOrphans(managedDocFiles) {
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
  const scriptExts = /\.(?:mjs|ps1|sh|bash)$/i;
  const isTestScript = (name) => /\.(?:test|spec)\.[a-z0-9]+$/i.test(name);
  const allScripts = walkFiles(path.join(ROOT, "scripts"), (_, n) => scriptExts.test(n));

  const refSources = [
    ...managedDocFiles,
    ...walkFiles(path.join(ROOT, ".github", "workflows"), (_, n) => /\.ya?ml$/i.test(n)),
    ...walkFiles(path.join(ROOT, "tests"), (_, n) => /\.(?:m?js|ps1|sh)$/i.test(n)),
    ...allScripts.filter((p) => toPosix(p) !== "scripts/check-hygiene.mjs"),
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
    ...allScripts.filter((p) => toPosix(p) !== "scripts/check-hygiene.mjs"),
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
    fix: "Diagnostics are CLI-only (`agyrs doctor|port-listeners|file-locks`); `-ShellTools` only accepts the 7 stateful shell MCP tools.",
  },
  {
    re: /\b(?:agyrs-code(?!-intel)|AGENTS\.unix\.md|mcp_config\.unix\.template\.json|install-plugin\.sh|check\.sh|Claude Code|hookSpecificOutput)\b|Unix pipe(?:line)?s|agyrs-shell:\/\/logs\//i,
    fix: "Remove references to retired Unix/macOS cross-platform artifacts (`agyrs-code`, `AGENTS.unix.md`, `install-plugin.sh`, `check.sh`, `Unix pipelines`), retired Claude Code hooks, and removed `agyrs-shell://logs/` resource templates.",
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
    fix: "Use v4 snake_case parameter names (`syntax_check`, `expected_rev`, `encoding`, `case_sensitive`, `verify_cwd`, `timeout_ms`, etc.) instead of retired v3 names.",
  },
  {
    re: /\b3\s+(?:Eager|常驻)\s*\+\s*9\s+(?:Lazy|懒加载)\b/i,
    exclude: new Set(["README.md", "README.zh-CN.md"]),
    fix: "Default unified surface is 5 eager + 5 lazy (10 MCP tools, opt-in job_*).",
  },
  {
    re: /\bAll\s+12\s+MCP\s+tools\b/i,
    only: new Set(["SECURITY.md"]),
    fix: "Catalog has 14 MCP tools (10 default + 4 opt-in job_*).",
  },
  {
    re: /\bIn-memory\s+caches\s+only\b/i,
    only: new Set(["SECURITY.md"]),
    fix: "Document private external PLUGIN_DATA persistence (index-cache, checkpoints, spill files, hook-state) instead of claiming in-memory only.",
  },
  {
    re: /enable\s+`?AGYRS_SHELL_SCRUB_ENV=1`?\s+by\s+default/i,
    only: new Set(["SECURITY.md"]),
    fix: "Plugin installs default to AGYRS_SHELL_REDACT_OUTPUT=1 and AGYRS_SHELL_SCRUB_ENV=0 (opt-in via -ScrubEnv).",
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

export function checkEmbeddedHelpAndSchemaDocs(helpSrc, toolsSrc, outlineCargoSrc) {
  const issues = [];
  const helpLines = splitFileLines(helpSrc);
  for (let i = 0; i < helpLines.length; i += 1) {
    const line = helpLines[i];
    if (/\\n\\\\$/.test(line)) {
      issues.push({
        rule: "STALE_EMBEDDED_DOC",
        location: `crates/agyrs-mcp/src/cli/help.rs:${i + 1}: ${line.trim()}`,
        fix: "Remove stray trailing backslash after `\\n\\` in `help.rs` string literal.",
      });
    }
    if (/--fuzzy[^\n]*CLI only/i.test(line)) {
      issues.push({
        rule: "STALE_EMBEDDED_DOC",
        location: `crates/agyrs-mcp/src/cli/help.rs:${i + 1}: ${line.trim()}`,
        fix: "Update `agyrs search --fuzzy` help text to reflect MCP `type: \"fuzzy\"` support.",
      });
    }
    if (/--format[^\n]*after commit/i.test(line)) {
      issues.push({
        rule: "STALE_EMBEDDED_DOC",
        location: `crates/agyrs-mcp/src/cli/help.rs:${i + 1}: ${line.trim()}`,
        fix: "`--format` runs before commit in `apply_edits`; update help wording to `before commit`.",
      });
    }
    if (RETIRED_UI_PREVIEW_RE.test(line)) {
      issues.push({
        rule: "STALE_UI_PREVIEW_REF",
        location: `crates/agyrs-mcp/src/cli/help.rs:${i + 1}: ${line.trim()}`,
        fix: "Remove retired MCP Apps UI preview wording (use `unified diff preview` instead).",
      });
    }
  }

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
        fix: "Update `agyrs-outline` package description to `lightweight (14 formats)` (32 total languages).",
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

function checkUtf8NoBomAndLf() {
  const targetExts = new Set([
    ".rs",
    ".md",
    ".mjs",
    ".js",
    ".ts",
    ".toml",
    ".yml",
    ".yaml",
    ".json",
    ".sh",
    ".py",
  ]);
  const isTarget = (_, name) => targetExts.has(path.extname(name).toLowerCase());
  const candidateFiles = [];

  for (const ent of fs.readdirSync(ROOT, { withFileTypes: true })) {
    if (ent.isFile() && isTarget(path.join(ROOT, ent.name), ent.name)) {
      candidateFiles.push(path.join(ROOT, ent.name));
    }
  }
  for (const dirName of ["crates", "scripts", "specs", "docs", "plugin", "skills", "tests", ".github"]) {
    candidateFiles.push(...walkFiles(path.join(ROOT, dirName), isTarget));
  }

  for (const file of candidateFiles) {
    const rel = toPosix(file);
    const buf = fs.readFileSync(file);
    if (buf.length >= 3 && buf[0] === 0xef && buf[1] === 0xbb && buf[2] === 0xbf) {
      addError(
        "UTF8_BOM",
        rel,
        "Save this file as UTF-8 without BOM."
      );
    }
    if (buf.includes(Buffer.from("\r\n"))) {
      addError(
        "CRLF_EOL",
        rel,
        "Convert line endings from CRLF to LF."
      );
    }
  }
}

function checkTestSandboxIsolation() {
  const helperPath = path.join(ROOT, "tests", "sandbox-env.mjs");
  if (!fs.existsSync(helperPath)) {
    addError(
      "TEST_SANDBOX_ISOLATION",
      "tests/sandbox-env.mjs is missing",
      "Keep shared buildIsolatedEnv helper in tests/sandbox-env.mjs to isolate black-box test processes."
    );
  } else {
    const helperText = readUtf8(helperPath);
    for (const token of [
      "LOCALAPPDATA",
      "XDG_STATE_HOME",
      "AGYRS_IPC_DIR",
      "clearDirectIpc",
    ]) {
      if (!helperText.includes(token)) {
        addError(
          "TEST_SANDBOX_ISOLATION",
          `tests/sandbox-env.mjs missing required isolation step: ${token}`,
          "Redirect LOCALAPPDATA, XDG_STATE_HOME, AGYRS_IPC_DIR and strip AGYRS_IPC_ENDPOINT / AGYRS_IPC_TOKEN."
        );
      }
    }
  }

  for (const rel of [
    "tests/run-blackbox-stress.mjs",
    "tests/unified-blackbox.mjs",
    "tests/shell-blackbox/run.mjs",
    "tests/s11-plugin-sync.mjs",
  ]) {
    const full = path.join(ROOT, ...rel.split("/"));
    if (!fs.existsSync(full)) continue;
    const text = readUtf8(full);
    if (!text.includes("sandbox-env.mjs") || !text.includes("buildIsolatedEnv(")) {
      addError(
        "TEST_SANDBOX_ISOLATION",
        `${rel} does not route child processes through buildIsolatedEnv`,
        "Import buildIsolatedEnv from sandbox-env.mjs and pass it to every agyrs subprocess."
      );
    }
  }

  const s11Path = path.join(ROOT, "tests", "s11-plugin-sync.mjs");
  if (fs.existsSync(s11Path)) {
    const s11Text = readUtf8(s11Path);
    const rawSyncCalls = [...s11Text.matchAll(/\brunSyncScript\s*\(/g)].length;
    if (rawSyncCalls !== 2) {
      addError(
        "TEST_SANDBOX_ISOLATION",
        `tests/s11-plugin-sync.mjs has ${rawSyncCalls} runSyncScript(...) matches (expected 2: function declaration + runSync wrapper)`,
        "Call runSync(...) in tests/s11-plugin-sync.mjs so every sync-plugin.ps1 run receives isolatedEnv."
      );
    }
    const verifyScriptRefs = [...s11Text.matchAll(/\bverifyScript\b/g)].length;
    if (verifyScriptRefs !== 2) {
      addError(
        "TEST_SANDBOX_ISOLATION",
        `tests/s11-plugin-sync.mjs references verifyScript ${verifyScriptRefs} times (expected 2: declaration + runVerifyInstall wrapper)`,
        "Route all verify-install.mjs calls through runVerifyInstall(...) with isolatedEnv."
      );
    }
    if (!s11Text.includes("env: isolatedEnv")) {
      addError(
        "TEST_SANDBOX_ISOLATION",
        "tests/s11-plugin-sync.mjs must pass env: isolatedEnv to verify-install, sync-plugin -Verify, and binaries",
        "Pass isolatedEnv to every child process in tests/s11-plugin-sync.mjs."
      );
    }
  }

  const cliItPath = path.join(ROOT, "crates", "agyrs-app", "tests", "cli_integration.rs");
  if (fs.existsSync(cliItPath)) {
    const cliText = readUtf8(cliItPath);
    const directSpawns = [...cliText.matchAll(/\bCommand::new\(BIN\)/g)].length;
    if (directSpawns !== 1) {
      addError(
        "TEST_SANDBOX_ISOLATION",
        `crates/agyrs-app/tests/cli_integration.rs has ${directSpawns} Command::new(BIN) calls (expected exactly 1 inside sandboxed_bin_cmd)`,
        "Route every agyrs binary spawn in cli_integration.rs through sandboxed_bin_cmd() or run_bin_with_env()."
      );
    }
    const cargoBinRefs = [...cliText.matchAll(/CARGO_BIN_EXE_agyrs/g)].length;
    if (cargoBinRefs !== 1) {
      addError(
        "TEST_SANDBOX_ISOLATION",
        `crates/agyrs-app/tests/cli_integration.rs references CARGO_BIN_EXE_agyrs ${cargoBinRefs} times (expected 1)`,
        "Keep BIN = env!(\"CARGO_BIN_EXE_agyrs\") as the sole binary path and spawn via sandboxed_bin_cmd()."
      );
    }
    for (const token of [
      'cmd.env("LOCALAPPDATA"',
      '.env("XDG_STATE_HOME"',
      '.env("AGYRS_IPC_DIR"',
      '.env_remove("AGYRS_IPC_ENDPOINT")',
      '.env_remove("AGYRS_IPC_TOKEN")',
    ]) {
      if (!cliText.includes(token)) {
        addError(
          "TEST_SANDBOX_ISOLATION",
          `crates/agyrs-app/tests/cli_integration.rs missing sandbox env setup: ${token}`,
          "Keep LOCALAPPDATA, XDG_STATE_HOME, AGYRS_IPC_DIR isolation and AGYRS_IPC_* stripping in configure_sandbox_env."
        );
      }
    }
  }
}

function checkJsSyntax() {
  const mjsFiles = [
    ...walkFiles(path.join(ROOT, "scripts"), (_, name) => name.endsWith(".mjs")),
    ...walkFiles(path.join(ROOT, "tests"), (_, name) => name.endsWith(".mjs")),
  ];
  for (const file of mjsFiles) {
    try {
      execFileSync(process.execPath, ["--check", file], {
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch (err) {
      const detail = String(err.stderr || err.message || err).trim().split(/\r?\n/)[0];
      addError(
        "JS_SYNTAX",
        `${toPosix(file)}: ${detail}`,
        "Fix the JavaScript syntax error so `node --check` passes."
      );
    }
  }
}

function runCli() {
  getRsFileCache().clear();
  crateSrcRsCache.clear();
  const rootCargo = readUtf8(path.join(ROOT, "Cargo.toml"));
  const members = parseWorkspaceMembers(rootCargo);
  const managedDocFiles = getManagedDocFiles();
  const rustSsot = loadRustSsot();
  checkDocsAndManifests(members);
  checkMarkdownLinksAndSpecs(managedDocFiles);
  checkCratesAndRustHygiene(members, rootCargo);
  checkWindowsScripts();
  checkTestSandboxIsolation();
  checkJsSyntax();
  checkUtf8NoBomAndLf();
  checkReachableExitsAndProvenance(rustSsot);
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
  const registrySrc = getRsFile(path.join(ROOT, "crates", "agyrs-app", "src", "registry.rs")).raw;
  const sessionHelpersSrc = getRsFile(
    path.join(ROOT, "crates", "agyrs-app", "src", "session_helpers.rs")
  ).raw;
  const protocolSrc = getRsFile(
    path.join(ROOT, "crates", "agyrs-mcp", "src", "protocol.rs")
  ).raw;
  const codeToolsSrc = getRsFile(
    path.join(ROOT, "crates", "agyrs-mcp", "src", "tools.rs")
  ).raw;
  const sessionSrc = getRsFile(
    path.join(ROOT, "crates", "agyrs-app", "src", "session.rs")
  ).raw;
  addIssues(checkWorkspaceRootsLockstep(protocolSrc, codeToolsSrc, sessionSrc));
  addIssues(
    checkAnalyzeActionLockstep(
      rustSsot.analyzeActions,
      analyzeRuleEntries,
      registrySrc,
      sessionHelpersSrc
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
  runCli();
}
