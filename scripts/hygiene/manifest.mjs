import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { buildRegistrationEnv } from "../child-env.mjs";
import { ROOT } from "./source.mjs";

export function resolveToolManifestBinary(binary, { root = ROOT, env = process.env } = {}) {
  const explicit = binary ?? env.AGYRS_BIN;
  const executable = process.platform === "win32" ? "agyrs.exe" : "agyrs";
  const targetDir = env.CARGO_TARGET_DIR
    ? path.resolve(root, env.CARGO_TARGET_DIR)
    : path.join(root, "target");
  if (explicit) {
    const resolved = path.resolve(explicit);
    try {
      if (fs.statSync(resolved).isFile()) return resolved;
    } catch {}
    throw new Error("No existing agyrs binary found. Pass --agyrs-bin <path> or set AGYRS_BIN. Hygiene never invokes Cargo.");
  }
  const profileCandidates = ["release", "debug", "drill"]
    .map((profile, order) => {
      const candidate = path.resolve(path.join(targetDir, profile, executable));
      try {
        const stat = fs.statSync(candidate);
        if (stat.isFile()) return { candidate, mtimeMs: stat.mtimeMs, order };
      } catch {}
      return null;
    })
    .filter(Boolean)
    .sort((a, b) => (b.mtimeMs - a.mtimeMs) || (a.order - b.order));
  if (profileCandidates.length > 0) return profileCandidates[0].candidate;
  const fallback = [
    path.join(root, executable),
    ...(env.PATH ?? "").split(path.delimiter).filter(Boolean).map(dir => path.join(dir, executable)),
  ];
  const resolved = fallback.map(candidate => path.resolve(candidate)).find(candidate => {
    try {
      return fs.statSync(candidate).isFile();
    } catch {
      return false;
    }
  });
  if (!resolved) {
    throw new Error("No existing agyrs binary found. Pass --agyrs-bin <path> or set AGYRS_BIN. Hygiene never invokes Cargo.");
  }
  return resolved;
}

export function loadToolManifest(binary) {
  return parseToolManifest(readToolManifest(binary));
}

export function readToolManifest(binary) {
  if (typeof binary !== "string" || !binary.trim()) {
    throw new Error("loadToolManifest requires an explicit agyrs binary path");
  }
  const binaryPath = path.resolve(binary);
  if (!fs.existsSync(binaryPath) || !fs.statSync(binaryPath).isFile()) {
    throw new Error("agyrs binary not found: " + binaryPath);
  }
  const output = execFileSync(binaryPath, ["schema", "--manifest"], {
    cwd: ROOT, encoding: "utf8", windowsHide: true, stdio: ["ignore", "pipe", "inherit"],
    env: buildRegistrationEnv({ AGYRS_MAX_INLINE_BYTES: null }),
  });
  return JSON.parse(output);
}

export function parseToolManifest(data) {
  const invalid = field => { throw new Error(`Invalid agyrs schema --manifest field: ${field}`); };
  if (data?.schema_version !== 1) invalid("schema_version");
  const { tools, profiles, inline_max_bytes: limits } = data;
  if (!Array.isArray(tools) || !tools.length) invalid("tools");
  for (const tool of tools) {
    if (typeof tool?.name !== "string" || !/^[a-z][a-z0-9_]*$/.test(tool.name) ||
        !["code", "shell"].includes(tool.engine) ||
        !(tool.cli_subcommand === null || (typeof tool.cli_subcommand === "string" && /^[a-z][a-z0-9-]*$/.test(tool.cli_subcommand))) ||
        typeof tool.read_only !== "boolean" || typeof tool.default_eager !== "boolean" ||
        typeof tool.codex_eager !== "boolean") invalid("tools");
  }
  function names(field, values, allowed) {
    if (!Array.isArray(values) || !values.length || new Set(values).size !== values.length ||
        values.some(name => typeof name !== "string" || !/^[a-z][a-z0-9_]*$/.test(name) ||
          (allowed && !allowed.includes(name)))) invalid(field);
    return values;
  }
  const allTools = names("tools", tools.map(tool => tool.name));
  const select = predicate => tools.filter(predicate).map(tool => tool.name);
  const codeTools = select(t => t.engine === "code");
  const shellTools = select(t => t.engine === "shell");
  const defaultUnifiedShellTools = names("default_unified_shell_tools", data.default_unified_shell_tools, shellTools);
  for (const [key, allowed] of [["all", allTools], ["code", codeTools], ["code+verify", codeTools], ["shell", shellTools]]) {
    names(`profiles.${key}`, profiles?.[key], allowed);
  }
  for (const host of ["generic", "antigravity", "codex"]) {
    if (!Number.isSafeInteger(limits?.[host]) || limits[host] < 1) invalid(`inline_max_bytes.${host}`);
  }
  const cliOnlyTools = names("cli_only_tools", data.cli_only_tools);
  if (cliOnlyTools.some(name => allTools.includes(name))) invalid("cli_only_tools");
  const ipcOnlyCodeTools = names("ipc_only_code_tools", data.ipc_only_code_tools, cliOnlyTools);
  const analyzeActions = names("analyze_actions", data.analyze_actions);
  const defaultEager = names("default_eager_tools", data.default_eager_tools, profiles.all);
  const codeEager = names("code_eager_tools", data.code_eager_tools, profiles.code);
  const shellEager = names("shell_eager_tools", data.shell_eager_tools, shellTools);
  // Only older v1 manifests lack a host policy. An explicit invalid value must fail closed.
  const codexDefaultTools = names("codex_default_tools",
    Object.hasOwn(data, "codex_default_tools") ? data.codex_default_tools : allTools, allTools);
  const codexEager = names("codex_eager_tools", data.codex_eager_tools, codexDefaultTools);
  const expectedDefaultEager = select(t => t.default_eager && profiles.all.includes(t.name));
  const expectedCodeEager = select(t => t.default_eager && profiles.code.includes(t.name));
  const expectedShellEager = select(t => t.default_eager && t.engine === "shell");
  const expectedCodexEager = select(t => t.codex_eager && codexDefaultTools.includes(t.name));
  const readOnlyDeniedTools = names("read_only_denied_tools", data.read_only_denied_tools, allTools);
  const expectedReadOnlyDenied = select(t => !t.read_only);
  const sameSet = (actual, expected) => actual.length === expected.length && expected.every(name => actual.includes(name));
  if (!sameSet(defaultEager, expectedDefaultEager) || !sameSet(codeEager, expectedCodeEager) ||
      !sameSet(shellEager, expectedShellEager) || !sameSet(codexEager, expectedCodexEager) ||
      !sameSet(readOnlyDeniedTools, expectedReadOnlyDenied)) {
    invalid("derived tool lists");
  }
  return {
    allTools, profiles, codeTools, shellTools, cliOnlyTools, ipcOnlyCodeTools, analyzeActions,
    pluginInlineBytes: limits.antigravity, defaultEager, codeEager, shellEager, codexEager,
    defaultUnifiedShellTools, codexDefaultTools,
    codeWriteTools: select(t => t.engine === "code" && !t.read_only),
    shellWriteTools: select(t => t.engine === "shell" && !t.read_only),
    readOnlyDeniedTools,
    ipcForwardableTools: names("ipc_forwardable_tools", data.ipc_forwardable_tools, [...codeTools, ...ipcOnlyCodeTools]),
    fileWriteTools: names("file_write_tools", data.file_write_tools, codeTools),
    workspaceRootTools: names("workspace_root_tools", data.workspace_root_tools),
    workspaceRootActions: names("workspace_root_actions", data.workspace_root_actions, analyzeActions),
  };
}
