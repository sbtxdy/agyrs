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
  const appRegistryProd = stripRustLex(
    extractProdEntries(appRegistrySrc).map((e) => e.rawLine).join("\n"),
    { maskStrings: false }
  );
  const codexEagerMatch = appRegistryProd.match(
    /if\s+kind\s*==\s*HostKind::Codex\b[\s\S]*?matches!\s*\(\s*name\s*,([\s\S]*?)\)/
  );
  const codexEager = codexEagerMatch
    ? [...codexEagerMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  if (codeEager.length === 0 || shellEager.length === 0 || codexEager.length === 0) {
    addError(
      "SSOT_EAGER_PARSE",
      `Could not parse default_eager code/shell/codex tool sets from ${appRegistryRel}`,
      `Keep default_eager and HostKind::Codex eager declarations in ${appRegistryRel} or update scripts/hygiene/contracts.mjs.`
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
    codexEager,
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

export function checkIpcAndWriteToolsLockstep(
  ssot,
  ipcModSrc,
  ipcConnSrc,
  ipcClientSrc,
  protocolSrc,
  codeToolsSrc,
  writeCliSources,
  supervisorProtoSrc = null
) {
  const issues = [];
  const forwardable = parseRustStringSlice(ipcModSrc ?? "", "IPC_FORWARDABLE_TOOLS");
  const expectedForwardable = [...ssot.codeTools, ...ssot.ipcOnlyCodeTools];
  if (!forwardable || forwardable.length === 0) {
    issues.push({
      rule: "IPC_FORWARDABLE_LOCKSTEP",
      location: "crates/agyrs-mcp/src/ipc/mod.rs missing IPC_FORWARDABLE_TOOLS slice",
      fix: "Keep pub const IPC_FORWARDABLE_TOOLS aligned with TOOL_SPECS + IPC_ONLY_CODE_TOOL_SPECS.",
    });
  } else {
    if (new Set(forwardable).size !== forwardable.length) {
      issues.push({
        rule: "IPC_FORWARDABLE_LOCKSTEP",
        location: "crates/agyrs-mcp/src/ipc/mod.rs IPC_FORWARDABLE_TOOLS contains duplicate tool names",
        fix: "Remove duplicate entries from IPC_FORWARDABLE_TOOLS.",
      });
    }
    const diff = diffSets(forwardable, expectedForwardable);
    if (!diff.ok) {
      issues.push({
        rule: "IPC_FORWARDABLE_LOCKSTEP",
        location: `crates/agyrs-mcp/src/ipc/mod.rs IPC_FORWARDABLE_TOOLS disagrees with TOOL_SPECS + IPC_ONLY_CODE_TOOL_SPECS (${formatSetDiff(diff)})`,
        fix: "Keep IPC_FORWARDABLE_TOOLS in exact lockstep with TOOL_SPECS + IPC_ONLY_CODE_TOOL_SPECS.",
      });
    }
  }

  const expectedDirectWriteTools = ssot.codeWriteTools.filter((name) => name !== "checkpoint");
  const prodOf = (src) =>
    stripRustLex(
      extractProdEntries(src ?? "").map((e) => e.rawLine).join("\n"),
      { maskStrings: false }
    );
  const protoProd = prodOf(protocolSrc);
  const toolsProd = prodOf(codeToolsSrc);
  const connProd = prodOf(ipcConnSrc);
  const clientProd = prodOf(ipcClientSrc);

  const fileWriteMatch = protoProd.match(
    /\bconst\s+FILE_WRITE_TOOLS\s*:\s*&\[&str\]\s*=\s*&\[([\s\S]*?)\];/
  );
  const declaredFileWrites = fileWriteMatch
    ? [...fileWriteMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  const fileWriteDiff = diffSets(declaredFileWrites, expectedDirectWriteTools);
  if (!fileWriteDiff.ok) {
    issues.push({
      rule: "WRITE_TOOL_SSOT_LOCKSTEP",
      location: `crates/agyrs-mcp/src/protocol.rs FILE_WRITE_TOOLS disagrees with TOOL_SPECS direct write tools (${formatSetDiff(fileWriteDiff)})`,
      fix: "Keep FILE_WRITE_TOOLS in crates/agyrs-mcp/src/protocol.rs aligned with TOOL_SPECS (!read_only && name != checkpoint).",
    });
  }
  if (!/\bfn\s+is_file_write_tool\s*\(/.test(protoProd)) {
    issues.push({
      rule: "WRITE_TOOL_SSOT_LOCKSTEP",
      location: "crates/agyrs-mcp/src/protocol.rs missing single-source helper `is_file_write_tool`",
      fix: "Expose pub fn is_file_write_tool(name: &str) -> bool backed by FILE_WRITE_TOOLS in protocol.rs.",
    });
  }

  // Detect any order-independent hardcoded write-tool match/slice expression outside declared SSOT
  // definitions (FILE_WRITE_TOOLS / TOOL_SPECS / tool_needs_workspace_roots).
  const stripExemptWriteBlocks = (prod) => {
    let cleaned = prod
      .replace(/\bconst\s+FILE_WRITE_TOOLS\s*:\s*&\[&str\]\s*=\s*&\[[\s\S]*?\];/g, "")
      .replace(/\bpub\s+const\s+TOOL_SPECS\s*:\s*&\[ToolSpec\]\s*=\s*&\[[\s\S]*?\];/g, "");
    const rootsFn = cleaned.match(/\bpub\s+fn\s+tool_needs_workspace_roots\b[^{]*\{/);
    if (rootsFn) {
      const block = extractBalancedBraceBlock(cleaned, rootsFn.index + rootsFn[0].length - 1);
      if (block) {
        cleaned = cleaned.slice(0, rootsFn.index) + cleaned.slice(rootsFn.index + rootsFn[0].length - 1 + block.length);
      }
    }
    return cleaned;
  };
  const hasHardcodedWriteList = (prod) => {
    const cleaned = stripExemptWriteBlocks(prod);
    const writeSet = new Set(expectedDirectWriteTools);
    // Check matches!(..., <pat>), slice literals &[...], and match arm patterns before `=>`.
    const candidateExprs = [
      ...[...cleaned.matchAll(/\bmatches!\s*\(([\s\S]*?)\)/g)].map((m) => m[1]),
      ...[...cleaned.matchAll(/&\[([^\]]*)\]/g)].map((m) => m[1]),
      ...[...cleaned.matchAll(/(?:Some\s*\([^)]*\)|\b(?:apply_edits|rename_symbol|code_actions|checkpoint)\b[^;{}\n]*?)=>/g)].map((m) => m[0]),
    ];
    for (const expr of candidateExprs) {
      const lits = new Set([...expr.matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1]));
      const writeHits = [...lits].filter((name) => writeSet.has(name));
      // Allow the intentional 2-tool verify/format schema pair ("apply_edits" + "rename_symbol")
      // when it does not include "code_actions" or "checkpoint".
      if (
        writeHits.length >= 3 ||
        (writeHits.length >= 2 && (lits.has("code_actions") || lits.has("checkpoint")))
      ) {
        return true;
      }
    }
    return false;
  };

  const checkedModules = [
    ["crates/agyrs-mcp/src/protocol.rs", protoProd],
    ["crates/agyrs-mcp/src/tools.rs", toolsProd],
    ["crates/agyrs-mcp/src/ipc/connection.rs", connProd],
    ["crates/agyrs-mcp/src/ipc/client.rs", clientProd],
  ];
  if (supervisorProtoSrc !== null) {
    checkedModules.push(["crates/agyrs-app/src/supervisor/protocol.rs", prodOf(supervisorProtoSrc)]);
  }
  for (const [rel, prod] of checkedModules) {
    if (!/\bis_file_write_tool\s*\(/.test(prod)) {
      issues.push({
        rule: "WRITE_TOOL_SSOT_LOCKSTEP",
        location: `${rel} does not delegate write-tool gating to is_file_write_tool(...)`,
        fix: `Use protocol::is_file_write_tool(...) in ${rel} instead of duplicating write-tool name lists.`,
      });
    }
    if (hasHardcodedWriteList(prod)) {
      issues.push({
        rule: "WRITE_TOOL_SSOT_LOCKSTEP",
        location: `${rel} still hardcodes a file-write tool match list`,
        fix: `Replace hardcoded write-tool match arms or slices in ${rel} with protocol::is_file_write_tool(...).`,
      });
    }
  }

  const coveredTools = new Set();
  for (const entry of writeCliSources ?? []) {
    coveredTools.add(entry.tool);
    const cliProd = prodOf(entry.text);
    if (!/\bhas_env_write_dir_policy\s*\(/.test(cliProd)) {
      issues.push({
        rule: "WRITE_CLI_POLICY_BYPASS",
        location: `${entry.rel} (${entry.tool}) does not call shared has_env_write_dir_policy() before IPC forwarding`,
        fix: `Use super::options::has_env_write_dir_policy() in ${entry.rel} so ENV_READ_ONLY_DIRS, ENV_WRITABLE_DIRS, and AGYRS_ALLOW_OUTSIDE_CWD all bypass resident IPC.`,
      });
    }
    if (/\bENV_READ_ONLY_DIRS\b/.test(cliProd)) {
      issues.push({
        rule: "WRITE_CLI_POLICY_BYPASS",
        location: `${entry.rel} duplicates raw ENV_READ_ONLY_DIRS env checks outside has_env_write_dir_policy()`,
        fix: `Delegate directory policy env checks in ${entry.rel} to super::options::has_env_write_dir_policy().`,
      });
    }
  }
  const writeCliDiff = diffSets(coveredTools, expectedDirectWriteTools);
  if (!writeCliDiff.ok) {
    issues.push({
      rule: "WRITE_CLI_POLICY_BYPASS",
      location: `Direct file-write CLI bypass guard coverage disagrees with TOOL_SPECS write tools (${formatSetDiff(writeCliDiff)})`,
      fix: "Register every non-checkpoint TOOL_SPECS write tool CLI handler in scripts/check-hygiene.mjs and route it through has_env_write_dir_policy().",
    });
  }
  return issues;
}

export function checkCodexAndHostProfilesLockstep(
  ssot,
  codexBundle,
  prefixBudgetSrc,
  syncCodexSrc,
  skillDirs,
  antigravityBundle = null
) {
  const issues = [];
  const parseJson = (rel, raw) => {
    try {
      return JSON.parse(raw ?? "");
    } catch (err) {
      issues.push({
        rule: "CODEX_MANIFEST_LOCKSTEP",
        location: `${rel} is invalid JSON: ${err.message}`,
        fix: `Fix JSON syntax in ${rel}.`,
      });
      return null;
    }
  };

  const pluginJson = parseJson("codex/plugin.json", codexBundle.pluginJson);
  if (pluginJson) {
    for (const [label, actual, expected] of [
      ["name", pluginJson.name, "agyrs"],
      ["version", pluginJson.version, "__VERSION__"],
      ["hooks", pluginJson.hooks, "./hooks/hooks.json"],
      ["skills", pluginJson.skills, "./skills/"],
      ["mcpServers", pluginJson.mcpServers, "./.mcp.json"],
      ["interface.logo", pluginJson.interface?.logo, "./assets/logo.svg"],
    ]) {
      if (actual !== expected) {
        issues.push({
          rule: "CODEX_MANIFEST_LOCKSTEP",
          location: `codex/plugin.json ${label}=${JSON.stringify(actual)} (expected ${JSON.stringify(expected)})`,
          fix: `Set ${label} to ${JSON.stringify(expected)} in codex/plugin.json.`,
        });
      }
    }
  }

  const marketJson = parseJson("codex/marketplace.json", codexBundle.marketplaceJson);
  if (marketJson) {
    const first = Array.isArray(marketJson.plugins) && marketJson.plugins.length === 1 ? marketJson.plugins[0] : null;
    if (
      marketJson.name !== "agyrs-local" ||
      !first ||
      first.name !== "agyrs" ||
      first.source?.path !== "./plugins/agyrs"
    ) {
      issues.push({
        rule: "CODEX_MANIFEST_LOCKSTEP",
        location: "codex/marketplace.json does not match single-plugin agyrs-local -> ./plugins/agyrs contract",
        fix: "Keep codex/marketplace.json aligned with scripts/sync-codex.ps1 expectations.",
      });
    }
  }

  const mcpJson = parseJson("codex/mcp.json", codexBundle.mcpJson);
  if (mcpJson) {
    const srv = mcpJson?.mcpServers?.agyrs ?? {};
    const args = Array.isArray(srv.args) ? srv.args : [];
    if (!args.includes("bin\\start-mcp.cmd")) {
      issues.push({
        rule: "CODEX_MANIFEST_LOCKSTEP",
        location: `codex/mcp.json args=${JSON.stringify(args)} missing "bin\\\\start-mcp.cmd"`,
        fix: 'Invoke "bin\\\\start-mcp.cmd" in codex/mcp.json.',
      });
    }
    const env = srv.env ?? {};
    for (const [key, expected] of [
      ["AGYRS_HOST_PROFILE", "codex"],
      ["AGYRS_SHELL_COMPACT_DEFAULT", "1"],
      ["AGYRS_SHELL_STRUCTURED_CONTENT", "0"],
      ["AGYRS_SHELL_REQUIRE_CWD", "1"],
      ["AGYRS_SHELL_SCRUB_ENV", "1"],
    ]) {
      if (env[key] !== expected) {
        issues.push({
          rule: "CODEX_MANIFEST_LOCKSTEP",
          location: `codex/mcp.json env.${key}=${JSON.stringify(env[key])} (expected ${JSON.stringify(expected)})`,
          fix: `Set env.${key} to ${JSON.stringify(expected)} in codex/mcp.json.`,
        });
      }
    }
  }

  const startCmd = codexBundle.startCmdIn ?? "";
  for (const token of [
    "%LOCALAPPDATA%\\agyrs-codex\\ipc",
    "%LOCALAPPDATA%\\agyrs-codex\\data",
    "AGYRS_HOST_PROFILE=codex",
    '"%~dp0agyrs.exe" hook-codex',
    "--tools __TOOLS__",
  ]) {
    if (!startCmd.includes(token)) {
      issues.push({
        rule: "CODEX_MANIFEST_LOCKSTEP",
        location: `codex/start-mcp.cmd.in missing required token ${JSON.stringify(token)}`,
        fix: `Preserve ${token} in codex/start-mcp.cmd.in so Codex stays isolated from Antigravity IPC/data.`,
      });
    }
  }

  const hookPy = codexBundle.codexHookPy ?? "";
  for (const token of [
    '"agyrs-codex"',
    '"ipc"',
    '"data"',
    'env["AGYRS_HOST_PROFILE"] = "codex"',
  ]) {
    if (!hookPy.includes(token)) {
      issues.push({
        rule: "CODEX_MANIFEST_LOCKSTEP",
        location: `codex/codex_hook.py missing required Codex isolation setting ${token}`,
        fix: `Keep ${token} aligned between codex/start-mcp.cmd.in and codex/codex_hook.py.`,
      });
    }
  }

  const hooksJson = parseJson("codex/hooks.json", codexBundle.hooksJson);
  if (hooksJson) {
    const hooksObj = hooksJson.hooks ?? {};
    for (const ev of ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse"]) {
      const entries = hooksObj[ev];
      if (!Array.isArray(entries) || entries.length === 0) {
        issues.push({
          rule: "CODEX_MANIFEST_LOCKSTEP",
          location: `codex/hooks.json missing required hook event '${ev}'`,
          fix: `Register '${ev}' in codex/hooks.json pointing to the hook-codex launcher.`,
        });
        continue;
      }
      if ((ev === "PreToolUse" || ev === "PostToolUse") && entries[0]?.matcher !== "^apply_patch$") {
        issues.push({
          rule: "CODEX_MANIFEST_LOCKSTEP",
          location: `codex/hooks.json ${ev} matcher=${JSON.stringify(entries[0]?.matcher)} (expected "^apply_patch$")`,
          fix: `Keep matcher "^apply_patch$" for ${ev} in codex/hooks.json.`,
        });
      }
      const cmd = entries[0]?.hooks?.[0]?.command ?? "";
      if (!cmd.includes("start-mcp.cmd") || !cmd.includes("hook-codex") || entries.length !== 1 || entries[0].hooks?.length !== 1) {
        issues.push({
          rule: "CODEX_MANIFEST_LOCKSTEP",
          location: `codex/hooks.json ${ev} needs one hook-codex command`,
          fix: `Route ${ev} in codex/hooks.json through start-mcp.cmd hook-codex.`,
        });
      }
    }
  }

  const budgetText = prefixBudgetSrc ?? "";
  const budgetCodeEagerMatch = budgetText.match(/\bconst\s+CODE_EAGER\s*=\s*\[([^\]]*)\]/);
  const budgetCodeEager = budgetCodeEagerMatch
    ? [...budgetCodeEagerMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  const codeEagerDiff = diffSets(budgetCodeEager, ssot.codeEager);
  if (!codeEagerDiff.ok) {
    issues.push({
      rule: "HOST_EAGER_LOCKSTEP",
      location: `scripts/prefix-budget.mjs CODE_EAGER disagrees with Rust SSOT (${formatSetDiff(codeEagerDiff)})`,
      fix: "Align CODE_EAGER in scripts/prefix-budget.mjs with crates/agyrs-app/src/registry.rs.",
    });
  }

  const budgetCodexEagerMatch = budgetText.match(
    /name:\s*"codex"[\s\S]*?\beager:\s*\[([^\]]*)\]/
  );
  const budgetCodexEager = budgetCodexEagerMatch
    ? [...budgetCodexEagerMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  const codexEagerDiff = diffSets(budgetCodexEager, ssot.codexEager);
  if (!codexEagerDiff.ok) {
    issues.push({
      rule: "HOST_EAGER_LOCKSTEP",
      location: `scripts/prefix-budget.mjs codex eager tools disagree with Rust SSOT (${formatSetDiff(codexEagerDiff)})`,
      fix: "Align codex eager list in scripts/prefix-budget.mjs with HostKind::Codex in crates/agyrs-app/src/registry.rs.",
    });
  }

  const budgetSkillsMatch = budgetText.match(/\bconst\s+EXPECTED_SKILLS\s*=\s*\[([^\]]*)\]/);
  const budgetSkills = budgetSkillsMatch
    ? [...budgetSkillsMatch[1].matchAll(/"([a-z0-9_-]+)"/g)].map((m) => m[1])
    : [];
  const budgetSkillsDiff = diffSets(budgetSkills, skillDirs);
  if (!budgetSkillsDiff.ok) {
    issues.push({
      rule: "HOST_SKILLS_LOCKSTEP",
      location: `scripts/prefix-budget.mjs EXPECTED_SKILLS disagrees with skills/ (${formatSetDiff(budgetSkillsDiff)})`,
      fix: "Align EXPECTED_SKILLS in scripts/prefix-budget.mjs with skills/*/SKILL.md.",
    });
  }

  const syncSkillsMatch = (syncCodexSrc ?? "").match(
    /foreach\s*\(\s*\$name\s+in\s+@\(([^)]*)\)\s*\)\s*\{[\s\S]{0,200}SKILL\.md/
  );
  const syncSkills = syncSkillsMatch
    ? [...syncSkillsMatch[1].matchAll(/['"]([a-z0-9_-]+)['"]/g)].map((m) => m[1])
    : [];
  const syncSkillsDiff = diffSets(syncSkills, skillDirs);
  if (!syncSkillsDiff.ok) {
    issues.push({
      rule: "HOST_SKILLS_LOCKSTEP",
      location: `scripts/sync-codex.ps1 skill list disagrees with skills/ (${formatSetDiff(syncSkillsDiff)})`,
      fix: "Align rendered skill list in scripts/sync-codex.ps1 with skills/*/SKILL.md.",
    });
  }

  if (antigravityBundle) {
    const syncPluginMatch = (antigravityBundle.syncPluginSrc ?? "").match(
      /foreach\s*\(\s*\$name\s+in\s+@\(([^)]*)\)\s*\)\s*\{[\s\S]{0,200}SKILL\.md/
    );
    const syncPluginSkills = syncPluginMatch
      ? [...syncPluginMatch[1].matchAll(/['"]([a-z0-9_-]+)['"]/g)].map((m) => m[1])
      : [];
    const syncPluginSkillsDiff = diffSets(syncPluginSkills, skillDirs);
    if (!syncPluginSkillsDiff.ok) {
      issues.push({
        rule: "HOST_SKILLS_LOCKSTEP",
        location: `scripts/sync-plugin.ps1 skill list disagrees with skills/ (${formatSetDiff(syncPluginSkillsDiff)})`,
        fix: "Align rendered skill list in scripts/sync-plugin.ps1 with skills/*/SKILL.md.",
      });
    }

    const verifyInstallMatch = (antigravityBundle.verifyInstallSrc ?? "").match(
      /\bconst\s+EXPECTED_SKILL_DIRS\s*=\s*\[([^\]]*)\]/
    );
    const verifyInstallSkills = verifyInstallMatch
      ? [...verifyInstallMatch[1].matchAll(/['"]([a-z0-9_-]+)['"]/g)].map((m) => m[1])
      : [];
    const verifyInstallDiff = diffSets(verifyInstallSkills, skillDirs);
    if (!verifyInstallDiff.ok) {
      issues.push({
        rule: "HOST_SKILLS_LOCKSTEP",
        location: `scripts/verify-install.mjs EXPECTED_SKILL_DIRS disagrees with skills/ (${formatSetDiff(verifyInstallDiff)})`,
        fix: "Align EXPECTED_SKILL_DIRS in scripts/verify-install.mjs with skills/*/SKILL.md.",
      });
    }

    const agyHooks = parseJson("plugin/hooks.template.json", antigravityBundle.hooksTemplateJson);
    if (agyHooks) {
      for (const [groupKey, eventKey, expectedSubcmd, expectedMatcher] of [
        ["agyrs-snapshot", "SessionStart", "session-start", null],
        ["agyrs-guard", "PreToolUse", "hook-pre-tool", "edit_file|write_file"],
        ["agyrs-invalidate", "PostToolUse", "hook-post-tool", "edit_file|write_file"],
        ["agyrs-notice", "PreInvocation", "hook-pre-invocation", null],
      ]) {
        const list = agyHooks?.[groupKey]?.[eventKey];
        if (!Array.isArray(list) || list.length === 0) {
          issues.push({
            rule: "ANTIGRAVITY_HOOKS_LOCKSTEP",
            location: `plugin/hooks.template.json missing ${groupKey}.${eventKey}`,
            fix: `Keep ${groupKey}.${eventKey} invoking __AGYRS_BIN_CMD__ ${expectedSubcmd} in plugin/hooks.template.json.`,
          });
          continue;
        }
        const entry = list[0];
        const cmd = expectedMatcher ? entry?.hooks?.[0]?.command ?? "" : entry?.command ?? "";
        if (!cmd.includes(`__AGYRS_BIN_CMD__ ${expectedSubcmd}`)) {
          issues.push({
            rule: "ANTIGRAVITY_HOOKS_LOCKSTEP",
            location: `plugin/hooks.template.json ${groupKey}.${eventKey} command=${JSON.stringify(cmd)} missing "__AGYRS_BIN_CMD__ ${expectedSubcmd}"`,
            fix: `Route ${groupKey}.${eventKey} to "__AGYRS_BIN_CMD__ ${expectedSubcmd}" in plugin/hooks.template.json.`,
          });
        }
        if (expectedMatcher && entry?.matcher !== expectedMatcher) {
          issues.push({
            rule: "ANTIGRAVITY_HOOKS_LOCKSTEP",
            location: `plugin/hooks.template.json ${groupKey}.${eventKey} matcher=${JSON.stringify(entry?.matcher)} (expected ${JSON.stringify(expectedMatcher)})`,
            fix: `Keep matcher ${JSON.stringify(expectedMatcher)} for ${groupKey}.${eventKey} in plugin/hooks.template.json.`,
          });
        }
      }
    }
  }

  return issues;
}
