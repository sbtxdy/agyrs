#!/usr/bin/env node
/**
 * Opt-in local experiment. Run on an idle Windows machine with Git Bash.
 * By default each sample starts a fresh MCP server and executes hostname.exe twice.
 * --micro compares the same commands and checks output with direct spawn on and off.
 * The first call is cold for that server only. OS caches stay in place.
 * The wait-only control holds foreground handoff constant while job_kill toggles
 * the private console in ExecutionService::build_launch_request and exec::runner.
 * No shared console, signal delivery, shell pool or installed host is involved.
 */
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { buildRegistrationEnv } from "./child-env.mjs";
import { buildIsolatedEnv } from "../tests/sandbox-env.mjs";
import { NativeStdioMcpClient } from "../tests/shell-blackbox/client.mjs";

const profiles = {
  sync: "exec",
  wait: "exec,job_wait",
  private: "exec,job_wait,job_kill",
};
const routes = ["native", "bash"];
const cases = Object.keys(profiles).flatMap(profile => routes.map(route => ({ profile, route })));
// Balanced six-condition order. Rotate one position in the case list each round
// so each condition visits each slot and precedes every other condition once.
const order = [0, 1, 5, 2, 4, 3];
const usage = "node scripts/bench-shell-startup.mjs [--rounds 24] [--bin <agyrs.exe>] [--micro] [--json]";

function sha256(file) {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

// Coarse load context for repeated runs. This includes the experiment itself.
function cpuTimes() {
  let total = 0, idle = 0;
  for (const { times } of os.cpus()) {
    idle += times.idle;
    total += Object.values(times).reduce((sum, time) => sum + time, 0);
  }
  return { total, idle };
}

function stats(values) {
  values.sort((a, b) => a - b);
  const quantile = p => {
    const i = (values.length - 1) * p;
    const x = values[Math.floor(i)];
    return +(x + (values[Math.ceil(i)] - x) * (i % 1)).toFixed(3);
  };
  return { p05: quantile(0.05), p50: quantile(0.5), p95: quantile(0.95) };
}

function summarize(rounds) {
  const timings = {};
  const differences = {};
  for (const { profile, route } of cases) {
    const key = `${profile}.${route}`;
    const rows = rounds.map(round => round[key]);
    timings[key] = {
      init: stats(rows.map(row => row.init)),
      first: stats(rows.map(row => row.first)),
      second: stats(rows.map(row => row.second)),
      both: stats(rows.map(row => row.first + row.second)),
    };
    differences[`${key} first - second`] = stats(rows.map(row => row.first - row.second));
  }
  function compare(left, right) {
    const delta = call => stats(rounds.map(round => round[left][call] - round[right][call]));
    differences[`${left} - ${right}`] = { first: delta("first"), second: delta("second") };
  }
  for (const route of routes) {
    compare(`private.${route}`, `wait.${route}`);
    compare(`wait.${route}`, `sync.${route}`);
  }
  for (const profile of Object.keys(profiles)) compare(`${profile}.bash`, `${profile}.native`);
  return { timings, differences };
}

async function withServer(binary, dir, profile, direct, run) {
  const cwd = path.join(dir, "workspace");
  fs.mkdirSync(cwd, { recursive: true });
  const env = buildIsolatedEnv(path.join(dir, "state"), {
    AGYRS_TOOLS: null, AGYRS_TOOL_PROFILE: null, AGYRS_EAGER_TOOLS: null,
    AGYRS_SHELL_DIRECT_SPAWN: direct, AGYRS_SHELL_SCRUB_ENV: "1",
    AGYRS_SHELL_PRESERVE_ENV: null, AGYRS_SHELL_COMPACT_DEFAULT: "1",
    AGYRS_SHELL_STRUCTURED_CONTENT: "0", BASH_ENV: null,
  }, buildRegistrationEnv());
  const client = new NativeStdioMcpClient(
    { name: "shell-startup", version: "1" }, { timeoutMs: 15_000 },
  );
  const call = async (input, verify) => {
    const start = performance.now();
    const response = await client.callTool({
      name: "exec", arguments: { cwd, ...input, timeout_ms: 10_000 },
    });
    const ms = performance.now() - start;
    if (response.isError) throw new Error(`exec failed for ${profile}`);
    const payload = JSON.parse(response.content[0].text);
    if (payload.exit_code !== 0 || !payload.stdout?.trim() || payload.stderr || payload.truncated) {
      throw new Error(`Invalid ${profile} result (${payload.error_code ?? payload.exit_code})`);
    }
    verify(payload.stdout);
    return ms;
  };
  try {
    const start = performance.now();
    await client.connect({
      command: binary, args: ["mcp", "--workspace", cwd, "--tools", profiles[profile]], cwd, env,
    });
    const init = performance.now() - start;
    if (client.getServerVersion()?.name !== "agyrs") throw new Error("Expected an agyrs MCP server");
    const tools = (await client.listTools()).tools.map(t => t.name).sort();
    if (tools.join(",") !== profiles[profile].split(",").sort().join(",")) {
      throw new Error(`Unexpected tools for ${profile}`);
    }
    return await run({ init, call, cwd, version: client.getServerVersion().version });
  } finally {
    await client.close();
  }
}

async function measureStartup(binary, dir, count) {
  const program = path.join(process.env.SystemRoot, "System32", "hostname.exe");
  if (!fs.statSync(program).isFile()) throw new Error("System32/hostname.exe is required.");
  const rounds = [];
  let output;
  function verify(value) {
    output ??= value;
    if (value !== output) throw new Error("hostname.exe output differed across samples");
  }
  for (let i = 0; i < count; i++) {
    const round = {};
    for (const slot of order) {
      const { profile, route } = cases[(i + slot) % cases.length];
      const key = `${profile}.${route}`;
      // A Bash builtin prevents the command parser from bypassing Bash. Use the
      // same absolute executable for both routes and never log its stdout.
      const input = route === "native"
        ? { program, args: [] }
        : { shell: "bash", command: `command '${program.replaceAll("\\", "/").replaceAll("'", "'\\''")}'` };
      round[key] = await withServer(binary, path.join(dir, `${i}-${key}`), profile, "1",
        async ({ call, init, version }) => ({
          init, first: await call(input, verify), second: await call(input, verify), version,
        }));
    }
    rounds.push(round);
  }
  return {
    version: rounds[0]["sync.native"].version, profiles,
    target: "System32/hostname.exe", ...summarize(rounds), rounds,
  };
}

// Use two long-lived, otherwise identical servers. Keep private consoles on both
// sides and alternate the order within each pair. direct_micro_tests.rs checks
// that the three-stage control falls outside the supported two-stage shortcut.
// Timings alone cannot establish which executable ran.
async function measureMicro(binary, dir, count) {
  const lines = Array.from({ length: 200 }, (_, i) => "line " + i + " 中文  ");
  const head = lines.slice(0, 5).join("\r\n") + "\r\n";
  const commands = [
    ["cat lines.txt | head -5", head],
    ["test -f lines.txt && tail -n 3 lines.txt", lines.slice(-3).join("\r\n")],
    ["printf '%s\\n' alpha beta | head -1", "alpha\n"],
    ["cat lines.txt | head -5 | tail -1", lines[4] + "\r\n"],
  ];
  return withServer(binary, path.join(dir, "off"), "private", "0", off =>
    withServer(binary, path.join(dir, "on"), "private", "1", async on => {
      const servers = { off, on };
      for (const { cwd } of [off, on]) {
        fs.writeFileSync(path.join(cwd, "lines.txt"), lines.join("\r\n"));
      }
      const rounds = [];
      for (let i = -1; i < count; i++) {
        const round = {};
        for (let j = 0; j < commands.length; j++) {
          const k = (commands.length + i + j) % commands.length;
          const [command, expected] = commands[k];
          const pair = {};
          for (const mode of (i + k) % 2 ? ["on", "off"] : ["off", "on"]) {
            pair[mode] = await servers[mode].call({ shell: "bash", command }, value => {
              if (value !== expected) throw new Error("Unexpected " + mode + " output for " + command);
            });
          }
          round[command] = pair;
        }
        if (i >= 0) rounds.push(round);
      }
      const timings = Object.fromEntries(commands.map(([command]) => {
        const rows = rounds.map(round => round[command]);
        return [command, {
          off: stats(rows.map(r => r.off)), on: stats(rows.map(r => r.on)),
          "off - on": stats(rows.map(r => r.off - r.on)),
        }];
      }));
      return { version: on.version, target: "micro", tools: profiles.private, timings, rounds };
    }));
}

async function measure(binary, count, micro) {
  if (process.platform !== "win32") throw new Error("This experiment requires Windows.");
  const hash = sha256(binary);
  const temp = fs.realpathSync(os.tmpdir());
  const dir = fs.mkdtempSync(path.join(temp, "agyrs-startup-"));
  try {
    const before = cpuTimes();
    const report = await (micro ? measureMicro : measureStartup)(binary, dir, count);
    const after = cpuTimes();
    const total = after.total - before.total;
    const cpuBusyPct = total > 0 ? +(100 * (1 - (after.idle - before.idle) / total)).toFixed(1) : null;
    if (sha256(binary) !== hash) throw new Error("agyrs binary changed during the experiment");
    return {
      sha256: hash, windows: os.release(), node: process.version, cpuBusyPct, count, unit: "ms", ...report,
    };
  } finally {
    if (fs.realpathSync(dir) !== dir || path.dirname(dir) !== temp) throw new Error("Unexpected experiment directory");
    fs.rmSync(dir, { recursive: true, maxRetries: 3 });
  }
}

function print(result) {
  console.log(`agyrs ${result.version} (${result.sha256}) on Windows ${result.windows}, Node ${result.node}`);
  console.log(`System CPU busy including experiment ${result.cpuBusyPct ?? "unknown"}%.`);
  console.log(`${result.count} rounds. Milliseconds, p05/p50/p95. No OS caches cleared.`);
  if (result.target === "micro") {
    console.log("Paired direct_spawn off vs on, both with private consoles. One warm-up round excluded.");
    console.log("Output and exit checks passed. The three-stage pipeline is the Bash control.");
    console.log("Direct spawn depends on local Git and the environment. The launch path is not measured.");
  } else {
    console.log(`${result.target} via program or Bash. Cold means first exec in a fresh MCP server.`);
    console.log("sync = exec alone, wait adds job_wait, private also adds job_kill.");
    console.log("init excludes tools/list. Both calls include MCP and command handling.");
  }
  const format = q => [q.p05, q.p50, q.p95].map(n => n.toFixed(2)).join("/");
  console.table(Object.fromEntries(Object.entries(result.timings).map(([key, row]) =>
    [key, Object.fromEntries(Object.entries(row).map(([name, q]) => [name, format(q)]))],
  )));
  if (result.target === "micro") return;
  console.log("Paired differences per round. private - wait estimates the cost of reserving a private console.");
  for (const [label, diff] of Object.entries(result.differences)) {
    console.log(label.padEnd(34), diff.first
      ? `first ${format(diff.first)}  second ${format(diff.second)}`
      : format(diff));
  }
}

const { values } = parseArgs({ options: {
  bin: { type: "string" }, rounds: { type: "string", default: "24" },
  micro: { type: "boolean" }, json: { type: "boolean" }, help: { type: "boolean", short: "h" },
} });
if (values.help) {
  console.log(usage);
  console.log("--micro compares direct_spawn off and on using small local files and literal input.");
  console.log("Use 1-120 rounds, preferably multiples of 6. Requires Git Bash and a Windows release build.");
} else {
  const count = Number(values.rounds);
  if (!Number.isInteger(count) || count < 1 || count > 120) throw new Error(usage);
  const binary = values.bin ? path.resolve(values.bin)
    : fileURLToPath(new URL("../target/release/agyrs.exe", import.meta.url));
  const result = await measure(binary, count, values.micro);
  if (values.json) console.log(JSON.stringify(result));
  else print(result);
}
