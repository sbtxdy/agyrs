import { execFile } from "node:child_process";
import { promisify } from "node:util";
import fs from "node:fs";
import path from "node:path";
import {
  ROOT,
  addError,
  toPosix,
  readUtf8,
  walkFiles,
} from "./source.mjs";

export function checkWindowsScripts() {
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

export function checkUtf8NoBomAndLf() {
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
  for (const dirName of ["crates", "scripts", "specs", "docs", "plugin", "codex", "skills", "tests", ".github"]) {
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

export function checkTestSandboxIsolation() {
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
    ...walkFiles(path.join(ROOT, "tests", "unified"), (_, name) => name.endsWith(".mjs")).map(toPosix),
    "tests/shell-blackbox/run.mjs",
    "tests/s11-plugin-sync.mjs",
    "tests/s12-schema-ipc.mjs",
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
    const cliModules = walkFiles(path.join(path.dirname(cliItPath), "cli_integration"), (_, name) => name.endsWith(".rs"));
    const cliText = [cliItPath, ...cliModules].map(readUtf8).join("\n");
    const directSpawns = [...cliText.matchAll(/\bCommand::new\(BIN\)/g)].length;
    if (directSpawns !== 1) {
      addError(
        "TEST_SANDBOX_ISOLATION",
        `cli_integration and its modules have ${directSpawns} Command::new(BIN) calls (expected exactly 1 inside sandboxed_bin_cmd)`,
        "Route every agyrs binary spawn in cli_integration.rs through sandboxed_bin_cmd() or run_bin_with_env()."
      );
    }
    const cargoBinRefs = [...cliText.matchAll(/CARGO_BIN_EXE_agyrs/g)].length;
    if (cargoBinRefs !== 1) {
      addError(
        "TEST_SANDBOX_ISOLATION",
        `cli_integration and its modules reference CARGO_BIN_EXE_agyrs ${cargoBinRefs} times (expected 1)`,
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

export async function checkJsSyntax() {
  const mjsFiles = [
    ...walkFiles(path.join(ROOT, "scripts"), (_, name) => name.endsWith(".mjs")),
    ...walkFiles(path.join(ROOT, "tests"), (_, name) => name.endsWith(".mjs")),
  ];
  const check = promisify(execFile);
  const batchSize = 4;
  for (let offset = 0; offset < mjsFiles.length; offset += batchSize) {
    const batch = mjsFiles.slice(offset, offset + batchSize);
    const results = await Promise.allSettled(batch.map(file =>
      check(process.execPath, ["--check", file], { encoding: "utf8", windowsHide: true })
    ));
    for (const [index, result] of results.entries()) {
      if (result.status === "fulfilled") continue;
      const err = result.reason;
      const detail = String(err.stderr || err.message || err).trim().split(/\r?\n/)[0];
      addError(
        "JS_SYNTAX",
        `${toPosix(batch[index])}: ${detail}`,
        "Fix the JavaScript syntax error so `node --check` passes."
      );
    }
  }
}
