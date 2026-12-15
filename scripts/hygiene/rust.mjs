import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import {
  ROOT,
  addError,
  addIssues,
  readUtf8,
  lineIndexAt,
  getRsFile,
  getSrcRsFiles,
  splitFileLines,
  walkFiles,
} from "./source.mjs";
import { checkIntraCrateModuleCycles } from "./cycles.mjs";

const MAX_PROD_LINES = 1_000;
const MAX_SRC_DEPTH = 4;

const ALLOWED_PRELUDE_GLOBS = new Set(["rayon::prelude::*"]);
export const CODE_ENGINE_CRATES = [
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
const BUILD_INFO = "agyrs-build-info";
const SHELL_DEPS = new Set(["agyrs-win32", "agyrs-core", BUILD_INFO]);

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

export function parseWorkspaceMembers(cargoToml) {
  const m = cargoToml.match(/members\s*=\s*\[([\s\S]*?)\]/);
  if (!m) return [];
  return [...m[1].matchAll(/"([^"]+)"/g)].map((x) => x[1]);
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
    if (crateName === BUILD_INFO && allWorkspaceDeps.length) {
      issues.push({
        rule: "BUILD_INFO_INTERNAL_DEP",
        location: `${member}/Cargo.toml depends on ${allWorkspaceDeps.join(", ")}`,
        fix: "Keep shared build metadata independent of all engine crates.",
      });
    }
    if (crateName === "agyrs-app" && allWorkspaceDeps.includes(crateName)) {
      issues.push({ rule: "APP_SELF_DEP", location: member, fix: "Remove the application self-dependency." });
    }
    if (crateName === "agyrs-shell") {
      for (const dep of allWorkspaceDeps) {
        if (!SHELL_DEPS.has(dep)) {
          issues.push({
            rule: "SHELL_REVERSE_DEP",
            location: `${member}/Cargo.toml depends on ${dep}`,
            fix: "Keep agyrs-shell isolated from downstream code-engine crates and agyrs-app (allowed dependencies are agyrs-win32, agyrs-core and agyrs-build-info).",
          });
        }
      }
    }
    if (CODE_ENGINE_CRATE_SET.has(crateName)) {
      for (const dep of allWorkspaceDeps) {
        if (WINDOWS_ONLY_CRATES.has(dep) && dep !== "agyrs-win32") {
          issues.push({
            rule: "CROSS_ENGINE_REVERSE_DEP",
            location: `${member}/Cargo.toml reverse-depends on ${dep}`,
            fix: "Use the agyrs-win32 base layer for native APIs. Keep shell and application wiring out of code-engine crates.",
          });
        }
      }
    } else if (crateName !== BUILD_INFO && !WINDOWS_ONLY_CRATES.has(crateName)) {
      issues.push({
        rule: "UNCLASSIFIED_WORKSPACE_CRATE",
        location: `${member}/Cargo.toml is missing a workspace dependency policy`,
        fix: "Classify the crate in scripts/hygiene/rust.mjs so reverse-dependency boundaries stay enforced.",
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
  ["agyrs-core/src/workspace/disk_cache.rs:save_repo_cache", "one consumer per nonempty snapshot queue, exits on drain"],
  ["agyrs-lsp/src/manager/reclaim.rs:schedule_idle_shutdown", "one weak timer per LSP client, cancelled on stop, kill or drop"],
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

export function parseTomlKeyValues(tomlText, sectionName) {
  const out = new Map();
  let inSection = false;
  for (const line of splitFileLines(tomlText)) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    const header = trimmed.match(/^\[([^\]]+)\]\s*(?:#.*)?$/);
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

// ---------------------------------------------------------------------------
// 3. Crate dependency boundaries & Rust production code hygiene
// ---------------------------------------------------------------------------
export function findProdUnwraps(prodEntries) {
  return prodEntries.filter(({ codeLine }) => /\.\s*unwrap\s*\(\s*\)/.test(codeLine));
}

// Check all Rust tokens, including test-only items and build scripts. The cached
// lexer masks comments and literals while preserving diagnostic line numbers.
export function checkNativeBoundaries(rel, stripped) {
  const issues = [];
  const ffi = "crates/agyrs-win32/src/win32/";
  const check = (pattern, rule, fix) => {
    const hit = pattern.exec(stripped);
    if (hit) issues.push({ rule, location: `${rel}:${lineIndexAt(stripped, hit.index) + 1}`, fix });
  };
  if (!rel.startsWith(ffi)) {
    check(/\bunsafe\b/, "UNSAFE_OUTSIDE_WIN32", "Keep unsafe code inside agyrs-win32/src/win32/.");
  }
  if (rel !== ffi + "console_break.rs") {
    check(/\b(?:FreeConsole|AttachConsole)\b/, "CONSOLE_SWITCH", "Keep console switching in console_break.rs.");
  }
  return issues;
}
export function checkCratesAndRustHygiene(members, rootCargoText) {
  addIssues(checkCrateDependencyBoundaries(members, loadCargoMetadataDeps(ROOT)));
  const expected = new Set([...CODE_ENGINE_CRATES, ...WINDOWS_ONLY_CRATES, BUILD_INFO]);
  for (const member of members) expected.delete(path.basename(member));
  for (const name of expected) {
    addError("MISSING_WORKSPACE_CRATE", name, "Register the crate in Cargo.toml workspace members.");
  }
  const crates = path.join(ROOT, "crates");
  for (const file of walkFiles(crates, (_, name) => name.endsWith(".rs"))) {
    const { rel, stripped } = getRsFile(file);
    addIssues(checkNativeBoundaries(rel, stripped));
  }
  for (const file of walkFiles(crates, (_, name) => name === "Cargo.toml")) {
    const rel = path.relative(ROOT, path.dirname(file)).split(path.sep).join("/");
    if (!members.includes(rel)) addError("UNCLASSIFIED_WORKSPACE_CRATE", rel, "Register the crate in the workspace.");
  }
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
          `Keep production paths within ${MAX_SRC_DEPTH} components under src/, including the filename.`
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

      const cfgHead = /#\s*(!?)\s*\[\s*cfg(?:_attr)?\s*\(|\bcfg\s*!\s*\(/g;
      for (const hit of findBalancedAttrs(prodCodeJoined, cfgHead)) {
        if (!/\b(?:windows|unix|target_os|target_family)\b/.test(hit.args)) continue;
        // Keep the application entry point's explicit rejection of unsupported targets.
        if (rel === "crates/agyrs-app/src/main.rs" &&
            /^#\s*\[\s*cfg\s*\(\s*not\s*\(\s*windows\s*\)\s*\)\s*\]\s*compile_error\s*!/.test(prodCodeJoined.slice(hit.index))) {
          continue;
        }
        const { lineNo, rawLine } = prodEntries[lineIndexAt(prodCodeJoined, hit.index)];
        addError(
          "WINDOWS_ONLY_CFG",
          `${rel}:${lineNo}: ${rawLine.trim()}`,
          "agyrs only supports Windows. Keep the Windows implementation unconditional and remove other platform branches."
        );
      }

      for (const { lineNo, rawLine, codeLine } of prodEntries) {
        const trimmedCode = codeLine.trim();
        if (!trimmedCode) continue;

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
