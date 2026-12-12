import path from "node:path";
import {
  ROOT,
  addError,
  getRsFile,
  splitFileLines,
  findRustLiteralEnd,
  stripRustLex,
  extractProdEntries,
} from "./source.mjs";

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
      `Keep \`pub const ${name}: ... = ...;\` in ${fileRel} or update scripts/hygiene/contracts.mjs.`
    );
    return null;
  }
  const expr = m[1].trim();
  const parts = expr.split("*").map((s) => s.trim().replace(/_/g, ""));
  if (parts.length === 0 || parts.some((p) => !/^\d+$/.test(p))) {
    addError(
      "SSOT_CONST_PARSE",
      `Unsupported integer expression for \`${name}\` in ${fileRel}: ${expr}`,
      `Use a plain integer literal or product expression in ${fileRel} or update parser in scripts/hygiene/contracts.mjs.`
    );
    return null;
  }
  return parts.reduce((acc, p) => acc * Number(p), 1);
}

export function parsePsStringArray(src, varName, fileRel) {
  const re = new RegExp(`\\$${varName}\\s*=\\s*@\\(([\\s\\S]*?)\\)`);
  const m = src.match(re);
  if (!m) {
    addError(
      "SYNC_CONST_PARSE",
      `Could not parse \`$${varName} = @(...)\` from ${fileRel}`,
      `Keep \`$${varName} = @(...)\` in ${fileRel} or update scripts/hygiene/contracts.mjs.`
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

export function assertExactStringSet(rule, location, actualIterable, expectedIterable, fix) {
  const diff = diffSets(actualIterable, expectedIterable);
  if (!diff.ok) {
    addError(rule, `${location} (${formatSetDiff(diff)})`, fix);
  }
}

export function parseAnalyzeActions(dispatchSrc, codeToolsSrc) {
  const dispatch = stripRustLex(dispatchSrc, { maskStrings: false });
  const tools = stripRustLex(codeToolsSrc, { maskStrings: false });
  const rows = dispatch.match(/\bstatic_actions!\s*\{([^}]*)\}/)?.[1];
  const adapters = tools.match(/\bstatic\s+ANALYZE_ACTIONS\b[^;]*?STATIC_ANALYZE_ACTIONS\s*,\s*&\[([^\]]*)\]/)?.[1];
  if (!rows || !adapters || !/"action"\s*,\s*s_enum\s*\(\s*&ANALYZE_ACTIONS\s*,/.test(tools)) {
    return [];
  }
  const actions = [...rows.matchAll(/:\s*"([a-z0-9_]+)"\s*=>/g)].map((match) => match[1]);
  const extra = [...adapters.matchAll(/"([a-z0-9_]+)"/g)].map((match) => match[1]);
  if (!actions.length || !extra.length || actions.length !== rows.split("=>").length - 1) return [];
  return actions.concat(extra);
}

export function loadRustSsot() {
  const coreLimitsRel = "crates/agyrs-core/src/limits.rs";
  const codeToolsRel = "crates/agyrs-mcp/src/tools.rs";
  const shellToolsRel = "crates/agyrs-shell/src/shared/tools.rs";
  const appRegistryRel = "crates/agyrs-app/src/registry.rs";

  const coreLimitsSrc = getRsFile(path.join(ROOT, ...coreLimitsRel.split("/"))).raw;
  const codeToolsSrc = getRsFile(path.join(ROOT, ...codeToolsRel.split("/"))).raw;
  const shellToolsSrc = getRsFile(path.join(ROOT, ...shellToolsRel.split("/"))).raw;
  const appRegistrySrc = getRsFile(path.join(ROOT, ...appRegistryRel.split("/"))).raw;

  const pluginInlineBytes = parseRustConstInt(coreLimitsSrc, "ANTIGRAVITY_INLINE_MAX_BYTES", coreLimitsRel);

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
      `Keep pub const TOOL_SPECS in ${codeToolsRel} or update scripts/hygiene/contracts.mjs.`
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
      `Keep pub const IPC_ONLY_CODE_TOOL_SPECS in ${codeToolsRel} or update scripts/hygiene/contracts.mjs.`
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
      `Keep pub const TOOL_NAMES and READ_ONLY_TOOLS in ${shellToolsRel} or update scripts/hygiene/contracts.mjs.`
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
      `Keep default_eager declarations in ${appRegistryRel} or update scripts/hygiene/contracts.mjs.`
    );
  }

  const defaultUnifiedShellTools = parseRustStringSlice(appRegistrySrc, "DEFAULT_UNIFIED_SHELL_TOOLS");
  if (!defaultUnifiedShellTools || defaultUnifiedShellTools.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse DEFAULT_UNIFIED_SHELL_TOOLS from ${appRegistryRel}`,
      `Keep pub const DEFAULT_UNIFIED_SHELL_TOOLS in ${appRegistryRel} or update scripts/hygiene/contracts.mjs.`
    );
  }

  const dispatchSrc = getRsFile(path.join(ROOT, "crates", "agyrs-analyze", "src", "dispatch.rs")).raw;
  const analyzeActions = parseAnalyzeActions(dispatchSrc, codeToolsSrc);
  if (analyzeActions.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse analyze action enum from ${codeToolsRel}`,
      `Keep static_actions! in dispatch.rs and s_enum(&ANALYZE_ACTIONS, ...) in ${codeToolsRel} or update parseAnalyzeActions.`
    );
  }

  return {
    pluginInlineBytes,
    codeTools,
    codeWriteTools,
    ipcOnlyCodeTools,
    analyzeActions,
    shellTools,
    shellWriteTools,
    defaultUnifiedShellTools: defaultUnifiedShellTools ?? [],
    codeEager,
    shellEager,
  };
}

function parseRustStringSlice(src, name) {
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

export function checkReadOnlyToolsLockstep(codeWriteTools, shellWriteTools, psReadOnlyDeniedTools) {
  const issues = [];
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
      fix: "Keep `dispatch_tool` name dispatch in crates/agyrs-mcp/src/tools.rs or update scripts/hygiene/contracts.mjs.",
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
      fix: "Check the static_actions! registry and the ANALYZE_ACTIONS schema binding.",
    });
    return issues;
  }

  const legacyCliHintRe =
    /`?\bagyrs\s+(?:[a-z0-9_-]+\|)*(?:diagnostics|semantic-refs|diff-impact|dep-graph|affected-tests|refs|repo-map|pack)\b/i;

  for (const entry of ruleEntries ?? []) {
    const rel = entry?.rel ?? "<rule>";
    const text = entry?.text ?? "";
    if (!analyzeActions.includes("task_context") || !/`analyze`.*`task_context`/.test(text)) {
      issues.push({
        rule: "ANALYZE_ACTION_LOCKSTEP",
        location: `${rel} needs a registered analyze action 'task_context' for navigation`,
        fix: "Keep the default `analyze` action `task_context` in the schema and routing rules.",
      });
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
      fix: "Keep `let moved = match name { ... }` in moved_tool_hint in crates/agyrs-app/src/registry.rs.",
    });
  } else {
    const analyzeKeyToAction = new Map();
    const sharedLookup = /\blet\s+&action\s*=\s*ANALYZE_ACTIONS\s*\.iter\(\)\s*\.find\(\|&&action\|\s*action\s*==\s*canonical\)\?/.test(movedBlock)
      && /MovedHint::Analyze\s*\{\s*action\s*,/.test(movedBlock);
    if (sharedLookup) {
      for (const action of analyzeActions) analyzeKeyToAction.set(action, action);
    }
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
          fix: `Route '${action}' through the shared ANALYZE_ACTIONS lookup in moved_tool_hint.`,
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
  if (!fnBody || !/\bmoved_tool_hint\(\s*&normalized,\s*false\s*\)/.test(fnBody)) {
    issues.push({
      rule: "ANALYZE_ACTION_LOCKSTEP",
      location: "crates/agyrs-app/src/session_helpers.rs missing shared analyze hints in format_unknown_tool_error",
      fix: "Use moved_tool_hint(&normalized, false) for MCP errors.",
    });
  }
  if (!/\bmoved_tool_hint\(\s*&normalized,\s*true\s*\)/.test(registryProd) ||
      !registryProd.includes("MCP `analyze` with action '{action}'")) {
    issues.push({
      rule: "ANALYZE_ACTION_LOCKSTEP",
      location: "crates/agyrs-app/src/registry.rs missing shared analyze schema hint",
      fix: "Use moved_tool_hint(&normalized, true) and emit the shared MCP analyze action hint.",
    });
  }

  return issues;
}

export function checkAppBoolEnvLockstep(envFlagsSrc, prodSources) {
  const issues = [];
  const appVars = parseRustStringSlice(envFlagsSrc, "APP_BOOL_ENV_VARS");
  const shellVars = parseRustStringSlice(envFlagsSrc, "SHELL_BOOL_ENV_VARS");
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
