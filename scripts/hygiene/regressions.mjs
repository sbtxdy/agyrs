import fs from "node:fs";
import path from "node:path";
import {
  ROOT,
  addError,
  addIssues,
  getRsFile,
  getSrcRsFiles,
} from "./source.mjs";

// ---------------------------------------------------------------------------
// 2b. Executable Non-Goal invariants (replacing prose rules with static guards)
// ---------------------------------------------------------------------------
export function checkEnforcedNonGoals() {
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
    path.join(ROOT, "crates", "agyrs-mcp", "src", "protocol", "standalone.rs"),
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

  // 7. Production code must pass workspace-relative paths (not absolute/canonical/walk-abs paths)
  //    to `is_test_path` / `test_base`, preventing ancestor `tests/` directories from zeroing scans.
  for (const crateEnt of fs.readdirSync(allCratesDir, { withFileTypes: true })) {
    if (!crateEnt.isDirectory()) continue;
    const srcDir = path.join(allCratesDir, crateEnt.name, "src");
    if (!fs.existsSync(srcDir)) continue;
    for (const f of getSrcRsFiles(srcDir)) {
      if (f.testOnly) continue;
      addIssues(findAbsPathTestPathViolations(f.rel, getRsFile(f.abs).prodEntries));
    }
  }
}

function extractBalancedParens(text, openParenIdx) {
  if (text[openParenIdx] !== "(") return null;
  let depth = 0;
  for (let i = openParenIdx; i < text.length; i += 1) {
    const ch = text[i];
    if (ch === "(") depth += 1;
    else if (ch === ")") {
      depth -= 1;
      if (depth === 0) return { endIdx: i, inner: text.slice(openParenIdx + 1, i) };
    }
  }
  return null;
}

function stripSafeRelHelpers(expr) {
  let out = expr;
  const helperRe = /\b(?:rel_posix_under|relative_prefix)\s*\(/g;
  let m;
  while ((m = helperRe.exec(out)) !== null) {
    const openIdx = m.index + m[0].length - 1;
    const balanced = extractBalancedParens(out, openIdx);
    if (!balanced) break;
    out = out.slice(0, m.index) + "__REL__" + out.slice(balanced.endIdx + 1);
    helperRe.lastIndex = m.index + "__REL__".length;
  }
  return out;
}

export function findAbsPathTestPathViolations(rel, prodEntries) {
  const issues = [];
  const joined = prodEntries.map((e) => e.codeLine).join("\n");
  const lineAtOffset = (offset) => {
    const idx = joined.slice(0, offset).split("\n").length - 1;
    return prodEntries[idx]?.lineNo ?? 1;
  };

  // Balanced-paren scan across multiline `is_test_path(...)` / `test_base(...)` calls.
  const callRe = /\b(?:is_test_path|test_base)\s*\(/g;
  const absExprRe =
    /\babs_path\b|\bcanon(?:_[a-z0-9_]+)?\b|\.join\s*\(|\.strip_prefix\s*\([^)]*\)\s*\.unwrap_or\s*\(/;
  for (const m of joined.matchAll(callRe)) {
    const openIdx = m.index + m[0].length - 1;
    const balanced = extractBalancedParens(joined, openIdx);
    if (!balanced) continue;
    const scrubbedArg = stripSafeRelHelpers(balanced.inner);
    if (absExprRe.test(scrubbedArg)) {
      const lineNo = lineAtOffset(m.index);
      const snippet = joined.slice(m.index, balanced.endIdx + 1).replace(/\s+/g, " ").trim();
      issues.push({
        rule: "NO_ABS_PATH_IN_TEST_PATH_CHECK",
        location: `${rel}:${lineNo}: ${snippet}`,
        fix: "Pass a workspace-relative path (e.g. rel_posix_under(...) or walk callback's 2nd `rel` arg) into is_test_path/test_base, never an absolute path.",
      });
    }
  }

  // Also detect `walk_repo_files(..., |p, _| ... is_test_path(p))` for both braced and brace-less closures.
  const walkCallRe = /\bwalk_repo_files\s*\(/g;
  for (const m of joined.matchAll(walkCallRe)) {
    const openIdx = m.index + m[0].length - 1;
    const balanced = extractBalancedParens(joined, openIdx);
    if (!balanced) continue;
    const closureMatch = balanced.inner.match(/\|\s*([A-Za-z_][A-Za-z0-9_]*)\s*,\s*[^|]*\|([\s\S]*)$/);
    if (!closureMatch) continue;
    const absParam = closureMatch[1];
    if (absParam === "_") continue;
    const body = closureMatch[2];
    const absUseRe = new RegExp(`\\b(?:is_test_path|test_base)\\s*\\(\\s*&?\\s*${absParam}\\b`);
    if (absUseRe.test(body)) {
      const lineNo = lineAtOffset(m.index);
      issues.push({
        rule: "NO_ABS_PATH_IN_TEST_PATH_CHECK",
        location: `${rel}:${lineNo}: walk_repo_files closure passes 1st abs-path parameter '${absParam}' into is_test_path/test_base`,
        fix: "Use the 2nd relative-path parameter `rel` of walk_repo_files (`is_test_path(Path::new(rel))`).",
      });
    }
  }
  return issues;
}
