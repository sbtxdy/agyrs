#!/usr/bin/env node
/**
 * Self-contained black-box regression & performance stress suite for `agyrs`.
 *
 * Zero external repo or npm dependencies — exercises the compiled release binary
 * (`target/release/agyrs.exe`) through its public interfaces.
 *
 * Usage:
 *   node tests/run-blackbox-stress.mjs [--json] [--bin <PATH>]
 */
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { fileURLToPath } from "node:url";
import { NativeStdioMcpClient } from "./shell-blackbox/client.mjs";
import { unifiedExecutionPermissions } from "./unified-permissions.mjs";
import { s11PluginPackagingAndSync } from "./s11-plugin-sync.mjs";
import { buildIsolatedEnv } from "./sandbox-env.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const RUST_ROOT = path.resolve(__dirname, "..");

function parseArgs(argv) {
  let binPath = path.join(RUST_ROOT, "target", "release", "agyrs.exe");
  let jsonMode = false;
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--json") {
      jsonMode = true;
    } else if (a === "--rust") {
      // Kept for backwards compatibility with documented commands.
    } else if (a === "--bin" && argv[i + 1]) {
      binPath = path.resolve(argv[++i]);
    } else if (a.startsWith("--bin=")) {
      binPath = path.resolve(a.slice("--bin=".length));
    } else {
      console.error(`Unknown argument: ${a}`);
      process.exit(2);
    }
  }
  return { binPath, jsonMode };
}

const { binPath: RUST_BIN, jsonMode: JSON_MODE } = parseArgs(process.argv.slice(2));

if (!fs.existsSync(RUST_BIN)) {
  console.error(`Rust release binary not found: ${RUST_BIN} (run \`cargo build --release\`)`);
  process.exit(1);
}

function makeTmpDir(prefix) {
  return fs.mkdtempSync(path.join(os.tmpdir(), `agyrs-bb-${prefix}-`));
}

const BB_STATE_DIR = makeTmpDir("state");

function writeFile(root, rel, content) {
  const abs = path.join(root, rel);
  fs.mkdirSync(path.dirname(abs), { recursive: true });
  fs.writeFileSync(abs, content, "utf8");
  return abs;
}

function runBin(args, { cwd = RUST_ROOT, input = undefined, timeout = 60_000, env = undefined } = {}) {
  try {
    const stdout = execFileSync(RUST_BIN, args, {
      cwd,
      input,
      env: buildIsolatedEnv(BB_STATE_DIR, env || {}),
      encoding: "utf8",
      maxBuffer: 16 * 1024 * 1024,
      timeout,
      stdio: ["pipe", "pipe", "pipe"],
    });
    return { status: 0, stdout, stderr: "" };
  } catch (err) {
    return {
      status: typeof err.status === "number" ? err.status : 1,
      stdout: typeof err.stdout === "string" ? err.stdout : "",
      stderr: typeof err.stderr === "string" ? err.stderr : String(err.message || err),
    };
  }
}

class McpClient extends NativeStdioMcpClient {
  constructor(bin, args = [], env = {}) {
    super({ name: "blackbox-stress", version: "1.0" }, { protocolVersion: "2025-03-26", timeoutMs: 30_000 });
    this._bin = bin;
    this._args = args;
    this._env = env;
  }

  async init() {
    await this.connect({
      command: this._bin,
      args: this._args,
      env: buildIsolatedEnv(BB_STATE_DIR, this._env),
    });
    assert.equal(this.getServerVersion()?.name, "agyrs");
  }

  async callTool(name, args) {
    const res = await super.callTool({ name, arguments: args });
    assert.ok(res, `tools/call ${name} missing result`);
    const text = res.content?.[0]?.text ?? "";
    const isError = Boolean(res.isError);
    assert.ok(
      Buffer.byteLength(text, "utf8") <= 9_800,
      `${name} exceeded 9800B ceiling: ${Buffer.byteLength(text, "utf8")}B`,
    );
    return { text, isError };
  }
}

async function s1McpFramingAndConcurrency() {
  const client = new McpClient(RUST_BIN);
  try {
    await client.init();
    const list = await client.listTools();
    const names = list.tools.map((t) => t.name);
    assert.deepEqual(names, [
      "batch_search",
      "apply_edits",
      "quick_outline",
      "read_slices",
      "checkpoint",
      "analyze",
      "rename_symbol",
      "inspect",
      "code_actions",
      "trace",
      "verify_delta",
      "changes",
      "exec",
      "exec_batch",
      "log_read",
    ]);

    const fullCatalogClient = new McpClient(RUST_BIN, [
      "mcp",
      "--tools",
      "batch_search,apply_edits,quick_outline,read_slices,checkpoint,analyze,rename_symbol,inspect,code_actions,trace,verify_delta,changes,exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill",
    ]);
    try {
      await fullCatalogClient.init();
      const fullList = await fullCatalogClient.listTools();
      assert.deepEqual(
        fullList.tools.map((t) => t.name),
        [
          "batch_search",
          "apply_edits",
          "quick_outline",
          "read_slices",
          "checkpoint",
          "analyze",
          "rename_symbol",
          "inspect",
          "code_actions",
          "trace",
          "verify_delta",
          "changes",
          "exec",
          "exec_batch",
          "job_start",
          "log_read",
          "job_wait",
          "job_list",
          "job_kill",
        ],
      );
    } finally {
      await fullCatalogClient.close();
    }

    for (const [demoted, expectedCli] of [
      ["diff_impact", "agyrs diff-impact"],
      ["dep_graph", "agyrs dep-graph"],
    ]) {
      const res = await client.callTool(demoted, { cwd: RUST_ROOT });
      assert.equal(res.isError, true, `${demoted} should return isError=true on MCP`);
      assert.ok(
        res.text.includes("moved to CLI") && res.text.includes(expectedCli),
        `${demoted}: ${res.text}`,
      );
    }

    const t0 = performance.now();
    const pings = await Promise.all(
      Array.from({ length: 40 }, () => client.request("ping")),
    );
    const concurrent40Ms = +(performance.now() - t0).toFixed(1);
    assert.equal(pings.length, 40);
    for (const p of pings) {
      assert.ok(p !== undefined);
    }

    // Content-Length batch + malformed NDJSON recovery on fresh short-lived stdio exchange.
    const batch = JSON.stringify([
      { jsonrpc: "2.0", id: 10, method: "ping" },
      { jsonrpc: "2.0", method: "notifications/initialized" },
      { jsonrpc: "2.0", id: 11, method: "resources/list" },
    ]);
    const framed = `Content-Length: ${Buffer.byteLength(batch, "utf8")}\r\n\r\n${batch}`;
    const clOut = runBin([], { input: framed });
    assert.equal(clOut.status, 0);
    assert.ok(clOut.stdout.startsWith("Content-Length: "));
    const sepIdx = clOut.stdout.indexOf("\r\n\r\n");
    assert.ok(sepIdx > 0, `missing header sep: ${clOut.stdout}`);
    const clBody = JSON.parse(clOut.stdout.slice(sepIdx + 4));
    assert.equal(Array.isArray(clBody) && clBody.length, 2, JSON.stringify(clBody));
    assert.ok(clBody.some((m) => m.id === 10) && clBody.some((m) => m.id === 11), JSON.stringify(clBody));

    const malformedOut = runBin([], {
      input: '{bad json\n{"jsonrpc":"2.0","id":99,"method":"ping"}\n',
    });
    assert.equal(malformedOut.status, 0);
    const lines = malformedOut.stdout.trim().split(/\r?\n/).map((l) => JSON.parse(l));
    assert.equal(lines.length, 2);
    const parseErr = lines.find((m) => m.error?.code === -32700);
    const pong = lines.find((m) => m.id === 99);
    assert.ok(parseErr, `expected -32700 parse error in ${JSON.stringify(lines)}`);
    assert.ok(pong, `expected id=99 ping response in ${JSON.stringify(lines)}`);

    return { ok: true, concurrent40Ms, toolsCount: names.length };
  } finally {
    await client.close();
  }
}

async function s2BatchSearchAndAstNoise(client) {
  const dir = makeTmpDir("search");
  try {
    for (let i = 0; i < 120; i++) {
      writeFile(
        dir,
        `src/mod_${String(i).padStart(3, "0")}.ts`,
        `// targetToken in comment ${i}\nexport function worker_${i}(v: number): number {\n  const label = "targetToken string";\n  return v + ${i};\n}\n`,
      );
    }
    writeFile(
      dir,
      "src/core.ts",
      `export function targetToken(x: number): number {\n  return x * 2;\n}\nexport function caller(): number {\n  // targetToken comment\n  const s = "targetToken";\n  return targetToken(21);\n}\n`,
    );

    const queries = [
      { type: "glob", pattern: "**/*.ts", with_stats: true },
      {
        type: "text",
        pattern: "targetToken",
        word_boundary: true,
        exclude_comments: true,
        exclude_strings: true,
        enclosing_role: "def",
      },
      {
        type: "text",
        pattern: "targetToken",
        word_boundary: true,
        exclude_comments: true,
        exclude_strings: true,
        enclosing_role: "ref",
      },
      ...Array.from({ length: 17 }, (_, i) => ({
        type: "text",
        pattern: `worker_${i * 5}`,
        output_mode: "files_with_matches",
      })),
    ];

    const t0 = performance.now();
    const res = await client.callTool("batch_search", { cwd: dir, queries });
    const batch20Ms = +(performance.now() - t0).toFixed(1);
    assert.equal(res.isError, false, res.text);
    assert.ok(res.text.includes("[def function targetToken"), res.text);
    assert.ok(res.text.includes("[ref in function caller"), res.text);
    assert.ok(!res.text.includes("targetToken comment"), res.text);
    assert.ok(!res.text.includes('"targetToken"'), res.text);

    return { ok: true, batch20Ms };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function s3QuickOutlineMultiLangAndHugeFile(client) {
  const dir = makeTmpDir("outline");
  try {
    const samples = {
      "a.ts": "/** Public adder. */\nexport function add(a: number, b: number): number {\n  return a + b;\n}\nfunction secret(): number { return 0; }\n",
      "b.rs": "pub struct Engine { pub id: u32 }\npub fn boot() -> Engine { Engine { id: 1 } }\n",
      "c.py": "class Runner:\n    def run(self):\n        return 1\n",
      "d.go": "package main\nfunc Serve() {}\n",
      "e.java": "public class App { public void start() {} }\n",
      "f.cs": "public class Service { public int Run() => 1; }\n",
      "g.c": "int compute(int x) { return x + 1; }\n",
      "h.cpp": "class Vec { public: int size() const { return 0; } };\n",
      "i.rb": "class Worker\n  def perform; end\nend\n",
      "j.php": "<?php\nfunction handle($x) { return $x; }\n",
      "k.md": "# Title\n## Section A\n### Details\n",
      "l.sql": "CREATE TABLE users (id INT PRIMARY KEY);\n",
    };
    for (const [name, body] of Object.entries(samples)) {
      writeFile(dir, name, body);
    }

    const hugeLines = [];
    for (let i = 0; i < 1500; i++) {
      hugeLines.push(`export function fn_${i}(x: number): number {\n  const a = x + ${i};\n  const b = a * 2;\n  return b;\n}`);
    }
    writeFile(dir, "huge.ts", hugeLines.join("\n"));

    const t0 = performance.now();
    const multi = await client.callTool("quick_outline", {
      cwd: dir,
      paths: Object.keys(samples),
    });
    const multi12Ms = +(performance.now() - t0).toFixed(1);
    assert.equal(multi.isError, false, multi.text);
    for (const sym of ["add", "Engine", "Runner", "Serve", "App", "Service", "compute", "Vec", "Worker", "handle", "Title", "users"]) {
      assert.ok(multi.text.includes(sym), `missing '${sym}' in 12-lang outline:\n${multi.text}`);
    }

    const t1 = performance.now();
    const huge = await client.callTool("read_slices", {
      cwd: dir,
      slices: [{ path: "huge.ts", symbol: "fn_1499" }],
    });
    const hugeBodyMs = +(performance.now() - t1).toFixed(1);
    assert.equal(huge.isError, false, huge.text);
    assert.ok(huge.text.includes("const a = x + 1499"), huge.text);

    const sigs = await client.callTool("quick_outline", {
      cwd: dir,
      paths: ["a.ts"],
      exported_only: true,
      signatures: true,
    });
    assert.equal(sigs.isError, false, sigs.text);
    assert.ok(sigs.text.includes("Public adder.") && sigs.text.includes("export function add"));
    assert.ok(!sigs.text.includes("return a + b") && !sigs.text.includes("secret"));

    return { ok: true, multi12Ms, hugeBodyMs };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function decodeExpectedBufferText(buf) {
  if (buf.length >= 2 && buf[0] === 0xff && buf[1] === 0xfe) {
    return buf.subarray(2).toString("utf16le");
  }
  if (buf.length >= 2 && buf[0] === 0xfe && buf[1] === 0xff) {
    return Buffer.from(buf.subarray(2)).swap16().toString("utf16le");
  }
  return buf.toString("utf8");
}

function assertAllExpectedFilesMatchBytes(rootDir, expectedMap) {
  for (const [rel, expectedBuf] of expectedMap) {
    const actualBuf = fs.readFileSync(path.join(rootDir, rel));
    if (!actualBuf.equals(expectedBuf)) {
      const expLines = decodeExpectedBufferText(expectedBuf).split("\n");
      const actLines = decodeExpectedBufferText(actualBuf).split("\n");
      const maxLen = Math.max(expLines.length, actLines.length);
      let diffLine = maxLen;
      for (let i = 0; i < maxLen; i++) {
        if (expLines[i] !== actLines[i]) {
          diffLine = i + 1;
          break;
        }
      }
      assert.fail(
        `S4 byte mismatch in ${rel} (expected ${expectedBuf.length}B, got ${actualBuf.length}B; first diff at line ${diffLine}: expected ${JSON.stringify(expLines[diffLine - 1])}, got ${JSON.stringify(actLines[diffLine - 1])})`,
      );
    }
  }
}

async function s4ApplyEditsAtomicUtf16SyntaxAndRollback(client) {
  const dir = makeTmpDir("edits");
  try {
    const edits50 = [];
    const expected50 = new Map();
    for (let i = 0; i < 50; i++) {
      const rel = `batch/f_${String(i).padStart(2, "0")}.ts`;
      const lines = Array.from({ length: 5 }, (_, k) => `export const v_${i}_${k} = ${k};`).join("\n") + "\n";
      const expectedLines = Array.from({ length: 5 }, (_, k) => `export const v_${i}_${k} = ${k + 100};`).join("\n") + "\n";
      writeFile(dir, rel, lines);
      expected50.set(rel, Buffer.from(expectedLines, "utf8"));
      edits50.push({
        path: rel,
        hunks: Array.from({ length: 5 }, (_, k) => ({
          target: `export const v_${i}_${k} = ${k};`,
          replacement: `export const v_${i}_${k} = ${k + 100};`,
        })),
      });
    }

    const t0 = performance.now();
    const bulk = await client.callTool("apply_edits", { cwd: dir, edits: edits50 });
    const atomic50Files250HunksMs = +(performance.now() - t0).toFixed(1);
    assert.equal(bulk.isError, false, bulk.text);
    assertAllExpectedFilesMatchBytes(dir, expected50);

    // UTF-16LE and UTF-16BE BOM + CRLF round-trip fidelity
    const u16Path = path.join(dir, "utf16.txt");
    const u16Body = Buffer.concat([
      Buffer.from([0xff, 0xfe]),
      Buffer.from("alpha = 1\r\nbeta = 2\r\n", "utf16le"),
    ]);
    const u16Expected = Buffer.concat([
      Buffer.from([0xff, 0xfe]),
      Buffer.from("alpha = 1\r\nbeta = 99\r\n", "utf16le"),
    ]);
    fs.writeFileSync(u16Path, u16Body);

    const u16BePath = path.join(dir, "utf16be.txt");
    const u16BeBody = Buffer.concat([
      Buffer.from([0xfe, 0xff]),
      Buffer.from("alpha = 1\r\nbeta = 2\r\n", "utf16le").swap16(),
    ]);
    const u16BeExpected = Buffer.concat([
      Buffer.from([0xfe, 0xff]),
      Buffer.from("alpha = 1\r\nbeta = 99\r\n", "utf16le").swap16(),
    ]);
    fs.writeFileSync(u16BePath, u16BeBody);

    const u16Res = await client.callTool("apply_edits", {
      cwd: dir,
      edits: [
        { path: "utf16.txt", hunks: [{ target: "beta = 2", replacement: "beta = 99" }] },
        { path: "utf16be.txt", hunks: [{ target: "beta = 2", replacement: "beta = 99" }] },
      ],
    });
    assert.equal(u16Res.isError, false, u16Res.text);
    assertAllExpectedFilesMatchBytes(
      dir,
      new Map([
        ["utf16.txt", u16Expected],
        ["utf16be.txt", u16BeExpected],
      ]),
    );

    writeFile(dir, "checked.ts", "export function ok(x: number): number {\n  return x + 1;\n}\n");
    const strictFail = await client.callTool("apply_edits", {
      cwd: dir,
      syntax_check: "strict",
      edits: [{ path: "checked.ts", hunks: [{ target: "return x + 1;", replacement: "return x + ;" }] }],
    });
    assert.equal(strictFail.isError, true, strictFail.text);
    assert.ok(strictFail.text.includes("Syntax check failed"), strictFail.text);
    assert.ok(fs.readFileSync(path.join(dir, "checked.ts"), "utf8").includes("return x + 1;"));

    const noRollback = await client.callTool("apply_edits", {
      cwd: dir,
      edits: [{ path: "checked.ts", hunks: [{ target: "return x + 1;", replacement: "return x + 2;" }] }],
      verify: "echo verify-fail-keep >&2 && exit 1",
    });
    assert.equal(noRollback.isError, false, noRollback.text);
    assert.ok(noRollback.text.includes("Verify [FAIL"), noRollback.text);
    assert.ok(fs.readFileSync(path.join(dir, "checked.ts"), "utf8").includes("return x + 2;"));

    const withRollback = await client.callTool("apply_edits", {
      cwd: dir,
      edits: [{ path: "checked.ts", hunks: [{ target: "return x + 2;", replacement: "return x + 999;" }] }],
      verify: "echo verify-fail-revert >&2 && exit 1",
      rollback_on_verify_fail: true,
    });
    assert.equal(withRollback.isError, true, withRollback.text);
    assert.ok(withRollback.text.includes("rolled back"), withRollback.text);
    assert.ok(fs.readFileSync(path.join(dir, "checked.ts"), "utf8").includes("return x + 2;"));

    return { ok: true, atomic50Files250HunksMs };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function s5DiffImpactAstAndCallers(client) {
  const dir = makeTmpDir("diff-impact");
  try {
    const git = (args) =>
      execFileSync("git", args, {
        cwd: dir,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
      });
    git(["init"]);
    git(["config", "user.email", "test@example.com"]);
    git(["config", "user.name", "Test"]);

    writeFile(dir, "src/math.ts", "export function calc(a: number): number {\n  return a + 1;\n}\n");
    writeFile(
      dir,
      "src/app.ts",
      `import { calc } from "./math";\n// calc(0) comment\nconst note = "calc(0)";\nexport const out = calc(10);\n`,
    );
    git(["add", "."]);
    git(["commit", "-m", "init"]);

    writeFile(
      dir,
      "src/math.ts",
      "export function calc(a: number, factor: number): number {\n  return a * factor;\n}\n",
    );

    const t0 = performance.now();
    const res = runBin(["diff-impact", "--with-callers"], { cwd: dir });
    const diffImpactMs = +(performance.now() - t0).toFixed(1);
    assert.equal(res.status, 0, res.stderr);
    assert.ok(res.stdout.includes("[SIG CHANGED]"), res.stdout);
    assert.ok(res.stdout.includes("src/app.ts:4"), res.stdout);
    assert.ok(!res.stdout.includes("src/app.ts:2"), res.stdout);
    assert.ok(!res.stdout.includes("src/app.ts:3"), res.stdout);

    return { ok: true, diffImpactMs };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function s6DepGraphCyclesAndNonCodeExclusion(client) {
  const dir = makeTmpDir("dep-graph");
  try {
    writeFile(dir, "src/a.ts", "import { b } from './b';\nexport const a = b + 1;\n");
    writeFile(dir, "src/b.ts", "import { a } from './a';\nexport const b = a - 1;\n");
    writeFile(dir, "Cargo.lock", "version = 3\n");
    writeFile(dir, "README.md", "# Docs\n");
    writeFile(dir, "config.json", '{"x":1}\n');

    const t0 = performance.now();
    const res = runBin(["dep-graph", ".", "--direction", "both", "--cycles"], { cwd: dir });
    const depGraphMs = +(performance.now() - t0).toFixed(1);
    assert.equal(res.status, 0, res.stderr);
    assert.ok(res.stdout.includes("Scanned: 2 files | Focus: 2 files"), res.stdout);
    assert.ok(res.stdout.includes("src/a.ts -> src/b.ts -> src/a.ts"), res.stdout);
    assert.ok(!res.stdout.includes("Cargo.lock") && !res.stdout.includes("README.md") && !res.stdout.includes("config.json"));

    return { ok: true, depGraphMs };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function s7SessionStartHook() {
  const dir = makeTmpDir("session-start");
  try {
    writeFile(dir, "Cargo.toml", '[package]\nname = "bb-snap"\nversion = "0.1.0"\n');
    writeFile(dir, "src/main.rs", "fn main() {}\n");

    const samples = [];
    for (let i = 0; i < 5; i++) {
      const t0 = performance.now();
      const out = runBin(["session-start"], {
        input: JSON.stringify({ workspacePaths: [dir] }),
      });
      samples.push(performance.now() - t0);
      assert.equal(out.status, 0, out.stderr);
      const parsed = JSON.parse(out.stdout);
      const text = parsed.injectSteps?.[0]?.systemMessage?.systemMessage ?? "";
      assert.ok(text.includes("bb-snap"), text);
      assert.ok(Buffer.byteLength(text, "utf8") <= 3_600, `snapshot exceeded 3600B`);
    }

    // Malformed stdin must fail-open cleanly with exit 0.
    const failOpen = runBin(["session-start"], { input: "{not json" });
    assert.equal(failOpen.status, 0);
    assert.doesNotThrow(() => JSON.parse(failOpen.stdout));

    samples.sort((a, b) => a - b);
    return {
      ok: true,
      p50Ms: +samples[Math.floor(samples.length / 2)].toFixed(1),
      maxMs: +samples[samples.length - 1].toFixed(1),
    };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function s8CliDualShellContracts() {
  const dir = makeTmpDir("cli");
  try {
    writeFile(dir, "src/lib.rs", "pub fn alpha() -> i32 { 1 }\nfn beta() -> i32 { alpha() }\n");

    const ver = runBin(["--version"], { cwd: dir });
    assert.equal(ver.status, 0);
    assert.match(ver.stdout.trim(), /^agyrs \d+\.\d+\.\d+$/);

    const snap = runBin(["snapshot", "."], { cwd: dir });
    assert.equal(snap.status, 0);

    const outl = runBin(["outline", "src/lib.rs", "--exported"], { cwd: dir });
    assert.equal(outl.status, 0);
    assert.ok(outl.stdout.includes("alpha") && !outl.stdout.includes("beta"));

    const searchBadMix = runBin(["search", "--json-stdin", "--mode", "summary"], {
      cwd: dir,
      input: '[{"type":"text","pattern":"alpha"}]',
    });
    assert.equal(searchBadMix.status, 2);

    const verifyPass = runBin(["verify", "echo", "ok-cli"], { cwd: dir });
    assert.equal(verifyPass.status, 0);
    assert.ok(verifyPass.stdout.includes("Verify [PASS"));

    const verifyFail = runBin(["verify", "echo boom-cli >&2 && exit 1"], { cwd: dir });
    assert.equal(verifyFail.status, 1);
    assert.ok(verifyFail.stderr.includes("boom-cli"));

    return { ok: true, version: ver.stdout.trim() };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function s9RegressionsAndNewFeatures(client) {
  const dir = makeTmpDir("regressions");
  try {
    // B1 + B2 + B3 + U2: apply_edits endTarget, ignoreIndentation, regex ${}, null hunks/renameTo
    writeFile(
      dir,
      "card.tsx",
      "export function UserCard({ user }: Props) {\n  if (user) {\n    return user.name;\n  }\n}\n",
    );
    const b1 = await client.callTool("apply_edits", {
      cwd: dir,
      edits: [
        {
          path: "card.tsx",
          hunks: [
            {
              target: "export function UserCard({ user }: Props) {",
              end_target: "}",
              replacement: "export function UserCard({ user }: Props) {\n  return user.id;\n}",
            },
          ],
        },
      ],
    });
    assert.equal(b1.isError, false, b1.text);
    const cardAfter = fs.readFileSync(path.join(dir, "card.tsx"), "utf8");
    assert.ok(cardAfter.includes("return user.id;") && !cardAfter.includes("if (user)"), cardAfter);

    writeFile(dir, "tpl.ts", "function greet(a: string) {\n  const label = a;\n  return label;\n}\n");
    const b2b3 = await client.callTool("apply_edits", {
      cwd: dir,
      edits: [
        {
          path: "tpl.ts",
          hunks: [
            {
              target: "const label = a;",
              replacement: "const msg = `hi`;\nconst label = a;",
              ignore_indentation: true,
            },
            {
              target: "return (label);",
              replacement: "return `${userId}:${$1}`;",
              regex: true,
            },
          ],
        },
        { path: "created.ts", create: "export const ok = 1;\n", hunks: null, rename_to: null },
      ],
    });
    assert.equal(b2b3.isError, false, b2b3.text);
    const tplAfter = fs.readFileSync(path.join(dir, "tpl.ts"), "utf8");
    assert.ok(tplAfter.includes("  const msg = `hi`;\n  const label = a;\n  return `${userId}:${label}`;"), tplAfter);

    // B4 + B8 + F1: batch_search AST def past many refs, glob !tests/, caseSensitive:false, fileType, maxDepth
    for (let i = 0; i < 55; i++) {
      writeFile(dir, `refs/r_${String(i).padStart(2, "0")}.rs`, "fn use_it() { needle_fn(); }\n");
    }
    writeFile(dir, "zz/def.rs", "pub fn needle_fn() -> i32 { 42 }\n");
    writeFile(dir, "tests/ignored.rs", "fn t() {}\n");
    writeFile(dir, "README.md", "# Hi\n");
    const searchRes = await client.callTool("batch_search", {
      cwd: dir,
      queries: [
        { type: "text", pattern: "needle_fn", enclosing_role: "def", max_results: 5 },
        { type: "glob", pattern: "**", kind: "directory", glob: "!tests/", max_depth: 1 },
        { type: "glob", pattern: "*readme*", case_sensitive: false },
        { type: "glob", pattern: "**", file_type: "rs", path: "zz" },
      ],
    });
    assert.equal(searchRes.isError, false, searchRes.text);
    assert.ok(searchRes.text.includes("zz/def.rs") && searchRes.text.includes("[def"), searchRes.text);
    assert.ok(!searchRes.text.includes("tests/\n") && searchRes.text.includes("README.md"), searchRes.text);

    // B5 + B6 + B7 + U4 + F3 + F4: quick_outline
    writeFile(
      dir,
      "api.ts",
      "export interface User { id: string; name: string; }\nexport class AuthService {\n  validate(u: User): Promise<{ ok: boolean }> {\n    return Promise.resolve({ ok: true });\n  }\n  other() { return 0; }\n}\n",
    );
    writeFile(
      dir,
      "trait.rs",
      "pub trait Runner {\n    fn run(&self) -> bool;\n}\n",
    );
    const outRes = await client.callTool("quick_outline", {
      cwd: dir,
      paths: ["api.ts", "trait.rs"],
      exported_only: true,
      signatures: true,
    });
    assert.equal(outRes.isError, false, outRes.text);
    assert.ok(outRes.text.includes("fn run") && outRes.text.includes("Promise<{ ok: boolean }>"), outRes.text);
    assert.ok(outRes.text.includes("id: string"), outRes.text);

    const f3Res = await client.callTool("read_slices", {
      cwd: dir,
      slices: [{ path: "api.ts", symbol: "AuthService.validate" }],
    });
    assert.equal(f3Res.isError, false, f3Res.text);
    assert.ok(f3Res.text.includes("Promise.resolve") && !f3Res.text.includes("other()"), f3Res.text);
    assert.ok(!f3Res.text.includes("L8:"), f3Res.text);

    const dirNamesRes = await client.callTool("quick_outline", {
      cwd: dir,
      paths: ["."],
      kinds: "iface,trait",
    });
    assert.equal(dirNamesRes.isError, false, dirNamesRes.text);
    assert.ok(
      dirNamesRes.text.includes("interface: User") && dirNamesRes.text.includes("trait: Runner"),
      dirNamesRes.text,
    );
    assert.ok(!dirNamesRes.text.includes("AuthService"), dirNamesRes.text);

    // B6-part2 + B9 + F2: diff_impact with mnemonicPrefix=true, Rust lifetime, main...WORKTREE
    const gitDir = path.join(dir, "repo");
    fs.mkdirSync(gitDir, { recursive: true });
    const git = (args) =>
      execFileSync("git", args, { cwd: gitDir, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
    git(["init", "-b", "main"]);
    git(["config", "user.email", "t@example.com"]);
    git(["config", "user.name", "Test"]);
    git(["config", "diff.mnemonicPrefix", "true"]);
    writeFile(gitDir, "src/lib.rs", "pub fn borrow<'a>(s: &'a str) -> &'a str {\n    s\n}\n");
    git(["add", "."]);
    git(["commit", "-m", "init"]);
    git(["checkout", "-b", "feat"]);
    writeFile(gitDir, "src/branch_only.rs", "pub fn on_branch() -> i32 { 1 }\n");
    git(["add", "src/branch_only.rs"]);
    git(["commit", "-m", "feat commit"]);
    git(["checkout", "main"]);
    writeFile(gitDir, "src/upstream.rs", "pub fn upstream_only() {}\n");
    git(["add", "src/upstream.rs"]);
    git(["commit", "-m", "upstream"]);
    git(["checkout", "feat"]);
    writeFile(gitDir, "src/lib.rs", "pub fn borrow<'a>(s: &'a str) -> &'a str {\n    let _x = 1;\n    s\n}\n");
    const diRes = runBin(["diff-impact", "--base", "main...WORKTREE"], { cwd: gitDir });
    assert.equal(diRes.status, 0, diRes.stderr);
    assert.ok(diRes.stdout.includes("src/lib.rs") && diRes.stdout.includes("src/branch_only.rs") && !diRes.stdout.includes("upstream.rs"), diRes.stdout);
    assert.ok(!diRes.stdout.includes("[SIG CHANGED]"), diRes.stdout);

    // B10 + U1 + F5: dep_graph JS/TS workspace + Rust parent-child cycle filter
    const monoDir = path.join(dir, "mono");
    writeFile(monoDir, "package.json", '{"workspaces":["packages/*"]}\n');
    writeFile(monoDir, "packages/shared/package.json", '{"name":"@acme/shared","main":"dist/index.js"}\n');
    writeFile(monoDir, "packages/shared/src/index.ts", "export const v = 1;\n");
    writeFile(monoDir, "packages/app/src/main.ts", "import { v } from '@acme/shared';\nexport const x = v;\n");
    const dgRes = runBin(["dep-graph", "packages/app/src/main.ts", "--direction", "deps"], { cwd: monoDir });
    assert.equal(dgRes.status, 0, dgRes.stderr);
    assert.ok(dgRes.stdout.includes("packages/shared/src/index.ts"), dgRes.stdout);

    // B11: CLI metacharacter quoting + search -t git flag passthrough
    const vMeta = runBin(["verify", "node", "-e", "console.log(1+2)"], { cwd: dir });
    assert.equal(vMeta.status, 0, vMeta.stderr);
    const gFlags = runBin(["search", "-t", "git", "status", "-s"], { cwd: gitDir });
    assert.equal(gFlags.status, 0, gFlags.stderr);
    assert.ok(gFlags.stdout.includes("src/lib.rs"), gFlags.stdout);

    return { ok: true };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function initGitRepo(repoDir) {
  fs.mkdirSync(repoDir, { recursive: true });
  const git = (args) =>
    execFileSync("git", args, {
      cwd: repoDir,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  git(["init", "-b", "main"]);
  git(["config", "user.email", "audit@example.com"]);
  git(["config", "user.name", "AuditTest"]);
  return git;
}

function toMsysPath(winPath) {
  const normalized = path.resolve(winPath).replace(/\\/g, "/");
  const match = /^([A-Za-z]):\/(.*)$/.exec(normalized);
  return match ? `/${match[1].toLowerCase()}/${match[2]}` : normalized;
}

async function s10CrossToolAndMsysCli(client) {
  const dir = makeTmpDir("cross-tool-msys");
  try {
    // 1. Cross-tool real-binary chain: apply_edits -> read_slices -> diff-impact -> batch_search(git diff)
    const repoA = path.join(dir, "repo-a");
    const gitA = initGitRepo(repoA);
    writeFile(
      repoA,
      "src/lib.rs",
      'pub struct Config { pub name: String }\nimpl Config {\n    pub fn new(name: &str) -> Self { Self { name: name.into() } }\n    pub fn default() -> Self { Self::new("x") }\n}\n',
    );
    writeFile(repoA, "src/app.rs", 'use crate::Config;\npub fn boot() -> Config { Config::new("prod") }\n');
    gitA(["add", "."]);
    gitA(["commit", "-m", "init"]);

    const editRes = await client.callTool("apply_edits", {
      cwd: repoA,
      edits: [
        {
          path: "src/lib.rs",
          hunks: [
            {
              target:
                'pub struct Config { pub name: String }\nimpl Config {\n    pub fn new(name: &str) -> Self { Self { name: name.into() } }\n    pub fn default() -> Self { Self::new("x") }\n}',
              replacement:
                'pub struct Config { pub name: String, pub id: u32 }\nimpl Config {\n    pub fn new(name: &str, id: u32) -> Self { Self { name: name.into(), id } }\n    pub fn default(id: u32) -> Self { Self::new("x", id) }\n}',
            },
          ],
        },
        { path: "src/newmod.rs", create: "pub fn brand_new_helper(v: i32) -> i32 { v + 1 }\n" },
      ],
    });
    assert.equal(editRes.isError, false, editRes.text);

    const readBack = await client.callTool("read_slices", {
      cwd: repoA,
      slices: [{ path: "src/lib.rs", symbol: "Config::new" }],
    });
    assert.equal(readBack.isError, false, readBack.text);
    assert.ok(readBack.text.includes("id: u32"), readBack.text);

    const di = runBin(["diff-impact"], { cwd: repoA });
    assert.equal(di.status, 0, di.stderr);
    assert.ok(di.stdout.includes("src/app.rs"), `missing Rust Config::new caller:\n${di.stdout}`);
    assert.ok(di.stdout.includes("[skipped: noise name]"), `missing noise skip marker:\n${di.stdout}`);
    assert.ok(di.stdout.includes("src/newmod.rs") && di.stdout.includes("brand_new_helper"), `missing untracked symbol:\n${di.stdout}`);

    const gitDiff = await client.callTool("batch_search", {
      cwd: repoA,
      queries: [{ type: "git", pattern: "diff -- src/lib.rs" }],
    });
    assert.equal(gitDiff.isError, false, gitDiff.text);
    assert.ok(gitDiff.text.includes("diff --git") && gitDiff.text.includes("id: u32"), gitDiff.text);

    // 2. Cross-cwd absolute-path CLI dep-graph (Rust qualified-path rdep + cycle isolation)
    const repoB = path.join(dir, "repo-b");
    const gitB = initGitRepo(repoB);
    writeFile(repoB, "Cargo.toml", '[package]\nname = "demo"\nversion = "0.1.0"\nedition = "2021"\n');
    writeFile(repoB, "src/lib.rs", "pub mod paths;\npub mod caller;\npub mod cyc_a;\npub mod cyc_b;\n");
    writeFile(repoB, "src/paths.rs", "pub fn normalize() {}\n");
    writeFile(repoB, "src/caller.rs", "pub fn run() { crate::paths::normalize(); }\n");
    writeFile(repoB, "src/cyc_a.rs", "use crate::cyc_b::b;\npub fn a() { b(); }\n");
    writeFile(repoB, "src/cyc_b.rs", "use crate::cyc_a::a;\npub fn b() { a(); }\n");
    gitB(["add", "."]);
    gitB(["commit", "-m", "init"]);

    const dg = runBin(
      ["dep-graph", path.join(repoB, "src/paths.rs"), "--direction", "rdeps", "--cycles"],
      { cwd: repoA },
    );
    assert.equal(dg.status, 0, dg.stderr);
    assert.ok(dg.stdout.includes("src/caller.rs"), `missing qualified-path rdep:\n${dg.stdout}`);
    assert.ok(!dg.stdout.includes("cyc_a.rs"), `unrelated cycle leaked into rdeps:\n${dg.stdout}`);

    // TypeScript generic signature changes and tsconfig aliases from a subproject cwd.
    const mono = path.join(dir, "poly-mono");
    const gitMono = initGitRepo(mono);
    writeFile(
      mono,
      "frontend/tsconfig.json",
      JSON.stringify({ compilerOptions: { baseUrl: ".", paths: { "@/*": ["src/*"] } } }),
    );
    writeFile(mono, "frontend/src/util.ts", "export function load<T extends { id: string }>(item: T): string { return item.id; }\n");
    writeFile(mono, "frontend/src/main.ts", "import { load } from '@/util';\nexport const out = load({ id: '1' });\n");
    gitMono(["add", "."]);
    gitMono(["commit", "-m", "init"]);

    writeFile(
      mono,
      "frontend/src/util.ts",
      "export function load<T extends { id: string }>(item: T, strict: boolean): string { return strict ? item.id : ''; }\n",
    );
    const diGen = runBin(["diff-impact"], { cwd: mono });
    assert.equal(diGen.status, 0, diGen.stderr);
    assert.ok(diGen.stdout.includes("SIG CHANGED") && diGen.stdout.includes("frontend/src/main.ts"), diGen.stdout);

    const dgSub = runBin(
      ["dep-graph", "src/main.ts", "--direction", "deps"],
      { cwd: path.join(mono, "frontend") },
    );
    assert.equal(dgSub.status, 0, dgSub.stderr);
    assert.ok(dgSub.stdout.includes("src/util.ts") && !dgSub.stdout.includes("External: @/util"), dgSub.stdout);
    // 3. Real-binary verify short output retention & Windows MSYS `/d/...` CLI paths + snapshot split
    const vShort = runBin(["verify", "node", "-e", "console.log('line1\\nline2\\nline3\\nline4')"], { cwd: dir });
    assert.equal(vShort.status, 0, vShort.stderr);
    assert.ok(vShort.stdout.includes("line1") && vShort.stdout.includes("line4"), vShort.stdout);

    const msysOut = runBin(["outline", toMsysPath(path.join(repoA, "src/lib.rs"))], { cwd: dir });
    assert.equal(msysOut.status, 0, msysOut.stderr);
    assert.ok(msysOut.stdout.includes("Config") && msysOut.stdout.includes("new"), msysOut.stdout);

    const msysSnap = runBin(["snapshot", toMsysPath(repoA)], { cwd: dir });
    assert.equal(msysSnap.status, 0, msysSnap.stderr);
    assert.ok(msysSnap.stdout.includes("Modified (1):") && msysSnap.stdout.includes("Untracked (1):"), msysSnap.stdout);

    return { ok: true };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function s12SchemaResourcesAndIpcBridge(client) {
  const t0 = performance.now();
  const wsDir = makeTmpDir("s12-ws");
  const ipcDir = makeTmpDir("s12-ipc");
  try {
    writeFile(wsDir, "README.md", "# S12 Workspace\n");
    writeFile(wsDir, "src/app.rs", "pub fn initial_symbol() -> i32 { 1 }\n");

    // 1) Phase A1: `agyrs schema` matches MCP `tools/list` single-source tool definitions.
    const listedTools = await client.listTools();
    const mcpTools = listedTools.tools || [];
    const schemaAll = runBin(["schema"], { cwd: wsDir });
    assert.equal(schemaAll.status, 0, schemaAll.stderr);
    const parsedAll = JSON.parse(schemaAll.stdout);
    const expectedSubcmds = ["search", "apply", "outline", "read", "checkpoint", "analyze", "rename-symbol"];
    assert.deepEqual(
      parsedAll.tools.slice(0, expectedSubcmds.length).map((t) => t.cli_subcommand),
      expectedSubcmds,
      "CLI schema must include expected cli_subcommand aliases",
    );
    const strippedCliTools = parsedAll.tools.map(({ cli_subcommand: _ignored, ...rest }) => rest);
    assert.deepEqual(strippedCliTools, mcpTools, "CLI schema must match MCP tools/list");

    const schemaByAlias = runBin(["schema", "search", "--pretty"], { cwd: wsDir });
    assert.equal(schemaByAlias.status, 0, schemaByAlias.stderr);
    assert.ok(schemaByAlias.stdout.includes("\n  "), "expected pretty-printed JSON");
    assert.equal(JSON.parse(schemaByAlias.stdout).name, "batch_search");

    const schemaUnknown = runBin(["schema", "no_such_tool"], { cwd: wsDir });
    assert.equal(schemaUnknown.status, 2);
    assert.ok(schemaUnknown.stderr.includes("batch_search"));

    // Both embedded skill guides are exposed under default `all`; log templates are retired.
    const resList = await client.request("resources/list", {});
    const resources = resList.resources || [];
    assert.deepEqual(
      resources.map((r) => r.uri),
      [
        "skill://agyrs-code-intel/SKILL.md",
        "skill://agyrs-edit-shell/SKILL.md",
      ],
      JSON.stringify(resources),
    );
    const editShellSkill = await client.request("resources/read", {
      uri: "skill://agyrs-edit-shell/SKILL.md",
    });
    assert.match(editShellSkill.contents?.[0]?.text || "", /agyrs-edit-shell/);
    const resTpls = await client.request("resources/templates/list", {});
    const templates = resTpls.resourceTemplates.map((t) => t.uriTemplate);
    assert.deepEqual(templates, []);

    for (const [uri, expectedCode] of [
      ["agyrs-shell://logs/log-1", -32002],
      ["skill://agyrs-unknown/SKILL.md", -32002],
      ["file:///etc/passwd", -32002],
      ["", -32602],
    ]) {
      await assert.rejects(
        () => client.request("resources/read", { uri }),
        (err) => err?.code === expectedCode,
        `expected MCP error ${expectedCode} for resources/read ${JSON.stringify(uri)}`,
      );
    }

    // 3) Phase C: Opt-in `--ipc` host bridge, write-through invalidation, fallback, and cleanup.
    let host = null;
    try {
      host = spawn(RUST_BIN, ["mcp", "--ipc"], {
        cwd: wsDir,
        env: buildIsolatedEnv(BB_STATE_DIR, { AGYRS_IPC_DIR: ipcDir }),
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
      });
    const discPath = path.join(ipcDir, `session-${host.pid}.json`);
    const deadline = performance.now() + 5000;
    while (!fs.existsSync(discPath) && performance.now() < deadline) {
      await new Promise((r) => setTimeout(r, 25));
    }
    assert.ok(fs.existsSync(discPath), `missing IPC discovery file ${discPath}`);
    const discRecord = JSON.parse(fs.readFileSync(discPath, "utf8"));
    assert.ok(discRecord.endpoint && discRecord.token.length === 32);

    const searchBefore = runBin(["search", "initial_symbol"], {
      cwd: wsDir,
      env: { AGYRS_IPC_DIR: ipcDir },
    });
    assert.equal(searchBefore.status, 0, searchBefore.stderr);
    assert.ok(searchBefore.stdout.includes("initial_symbol"));

    const applyPatch = JSON.stringify({
      edits: [
        {
          path: "src/app.rs",
          hunks: [{ target: "initial_symbol", replacement: "updated_symbol" }],
        },
      ],
    });
    const applyRes = runBin(["apply", "--json-stdin"], {
      cwd: wsDir,
      input: applyPatch,
      env: { AGYRS_IPC_DIR: ipcDir },
    });
    assert.equal(applyRes.status, 0, applyRes.stderr);

    const searchAfter = runBin(["search", "updated_symbol"], {
      cwd: wsDir,
      env: { AGYRS_IPC_DIR: ipcDir },
    });
    assert.equal(searchAfter.status, 0, searchAfter.stderr);
    assert.ok(searchAfter.stdout.includes("updated_symbol"));

    writeFile(wsDir, "src/app.rs", "pub fn external_write() -> i32 { 2 }\n");
    const hook = runBin(["hook-post-tool"], {
      cwd: wsDir, env: { AGYRS_IPC_DIR: ipcDir },
      input: JSON.stringify({ workspacePaths: [wsDir], toolCall: { name: "edit_file", args: { Path: "src/app.rs" } } }),
    });
    assert.equal(hook.status, 0, hook.stderr);
    assert.deepEqual(JSON.parse(hook.stdout), {});
    const externalRead = runBin(["read", "src/app.rs:1-1"], {cwd:wsDir, env:{AGYRS_IPC_DIR:ipcDir}});
    assert.equal(externalRead.status,0,externalRead.stderr);
    assert.match(externalRead.stdout,/external_write/);

    const badTokenFallback = runBin(["search", "external_write"], {
      cwd: wsDir,
      env: {
        AGYRS_IPC_DIR: ipcDir,
        AGYRS_IPC_ENDPOINT: discRecord.endpoint,
        AGYRS_IPC_TOKEN: "00000000000000000000000000000000",
      },
    });
    assert.equal(badTokenFallback.status, 0, badTokenFallback.stderr);
    assert.ok(badTokenFallback.stdout.includes("external_write"));

    const noIpcRes = runBin(["search", "--no-ipc", "external_write"], {
      cwd: wsDir,
      env: { AGYRS_IPC_DIR: ipcDir },
    });
    assert.equal(noIpcRes.status, 0, noIpcRes.stderr);

    // Verify demoted CLI-only analyze tools still execute in-process via warm IPC (never fallback).
    const callIpcPipe = (tool, args) => new Promise((resolve, reject) => {
      const sock = net.connect(discRecord.endpoint, () => {
        sock.write(JSON.stringify({ v: 1, token: discRecord.token, tool, arguments: args, cwd: wsDir }) + "\n");
      });
      let raw = "";
      sock.setEncoding("utf8");
      sock.on("data", (chunk) => {
        raw += chunk;
        const nl = raw.indexOf("\n");
        if (nl !== -1) {
          sock.end();
          resolve(JSON.parse(raw.slice(0, nl)));
        }
      });
      sock.on("error", reject);
    });
    const dgIpc = await callIpcPipe("dep_graph", { paths: ["src/app.rs"], direction: "deps" });
    assert.equal(dgIpc.ok, true, JSON.stringify(dgIpc));
    assert.notEqual(dgIpc.fallback, true, JSON.stringify(dgIpc));
    assert.equal(dgIpc.is_error, false, dgIpc.text);
    assert.ok(dgIpc.text.includes("src/app.rs"), dgIpc.text);

    const diIpc = await callIpcPipe("diff_impact", { with_callers: false });
    assert.equal(diIpc.ok, true, JSON.stringify(diIpc));
    assert.notEqual(diIpc.fallback, true, JSON.stringify(diIpc));

    const dgCliViaIpc = runBin(["dep-graph", "src/app.rs"], {
      cwd: wsDir,
      env: { AGYRS_IPC_DIR: ipcDir },
    });
    assert.equal(dgCliViaIpc.status, 0, dgCliViaIpc.stderr);
    assert.ok(dgCliViaIpc.stdout.includes("src/app.rs"), dgCliViaIpc.stdout);

    host.stdin.end();
    await new Promise((resolve) => host.once("close", resolve));
    host = null;
    assert.ok(!fs.existsSync(discPath), "IPC discovery file must be deleted on host exit");

    return { ok: true, elapsedMs: +(performance.now() - t0).toFixed(1) };
    } finally {
      if (host && host.exitCode === null && host.signalCode === null) {
        try {
          host.stdin.end();
        } catch {
          // Ignore pipe close errors during failure cleanup.
        }
        host.kill();
        await new Promise((resolve) => host.once("close", resolve));
      }
    }
  } finally {
    fs.rmSync(wsDir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 });
    fs.rmSync(ipcDir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 });
  }
}

async function main() {
  try {
    const totalStart = performance.now();
    const s1 = await s1McpFramingAndConcurrency();

    const client = new McpClient(RUST_BIN);
    let s2, s3, s4, s5, s6, s9, s10, s12;
    try {
      await client.init();
      s2 = await s2BatchSearchAndAstNoise(client);
      s3 = await s3QuickOutlineMultiLangAndHugeFile(client);
      s4 = await s4ApplyEditsAtomicUtf16SyntaxAndRollback(client);
      s5 = await s5DiffImpactAstAndCallers(client);
      s6 = await s6DepGraphCyclesAndNonCodeExclusion(client);
      s9 = await s9RegressionsAndNewFeatures(client);
      s10 = await s10CrossToolAndMsysCli(client);
      s12 = await s12SchemaResourcesAndIpcBridge(client);
    } finally {
      await client.close();
    }

    const permissions = await unifiedExecutionPermissions({ binary: RUST_BIN, McpClient, runBin, makeTmpDir });
    const s7 = s7SessionStartHook();
    const s8 = s8CliDualShellContracts();
    const s11 = await s11PluginPackagingAndSync({
      repoRoot: RUST_ROOT,
      binPath: RUST_BIN,
      makeTmpDir,
    });

    const report = {
      ok: true,
      binary: RUST_BIN,
      totalElapsedSec: +((performance.now() - totalStart) / 1000).toFixed(2),
      scenarios: {
        s1_mcp_framing_and_concurrency: s1,
        s2_batch_search_20q_ast: s2,
        s3_quick_outline_multilang_and_huge: s3,
        s4_apply_edits_50f_utf16_syntax_rollback: s4,
        s5_diff_impact_sig_and_callers: s5,
        s6_dep_graph_cycles_and_exclusion: s6,
        s7_session_start_hook: s7,
        s8_cli_dual_shell_contracts: s8,
        s9_regressions_and_new_features: s9,
        s10_cross_tool_and_msys_cli: s10,
        s11_plugin_packaging_and_sync: s11,
        s12_schema_resources_and_ipc: s12,
        unified_execution_permissions: permissions,
      },
    };

    if (JSON_MODE) {
      console.log(JSON.stringify(report, null, 2));
    } else {
      console.log(`PASS: all 12 self-contained black-box scenarios succeeded in ${report.totalElapsedSec}s`);
      console.log(`  S1 MCP 40-way concurrent ping : ${s1.concurrent40Ms} ms`);
      console.log(`  S2 batch_search 20q + AST     : ${s2.batch20Ms} ms`);
      console.log(`  S3 outline 12 langs / 6k body : ${s3.multi12Ms} ms / ${s3.hugeBodyMs} ms`);
      console.log(`  S4 apply_edits 50f/250hunks   : ${s4.atomic50Files250HunksMs} ms`);
      console.log(`  S5 diff_impact + callers      : ${s5.diffImpactMs} ms`);
      console.log(`  S6 dep_graph + cycles         : ${s6.depGraphMs} ms`);
      console.log(`  S7 session-start p50 / max    : ${s7.p50Ms} ms / ${s7.maxMs} ms`);
      console.log(`  S8 CLI dual-shell contracts   : ${s8.version}`);
      console.log(`  S9 regressions B1-B11/U1-6/F1-5: ok`);
      console.log(`  S10 cross-tool + MSYS + verify: ok`);
      console.log(`  S11 plugin sync (${s11.platform}${s11.lockedHotSwapTested ? ", locked hot-swap" : ""}): ${s11.elapsedMs} ms`);
      console.log(`  S12 schema + resources + IPC  : ${s12.elapsedMs} ms`);
    }
  } finally {
    fs.rmSync(BB_STATE_DIR, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 });
  }
}

main().catch((err) => {
  console.error("FAIL:", err?.stack || err);
  process.exit(1);
});
