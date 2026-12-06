import assert from "node:assert/strict";
import { once } from "node:events";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";

async function findSession(dir) {
  for (let attempt = 0; attempt < 100; attempt++) {
    const name = fs.readdirSync(dir).find((file) => /^session-\d+\.json$/.test(file));
    if (name) return JSON.parse(fs.readFileSync(path.join(dir, name), "utf8"));
    await delay(20);
  }
  throw new Error("The unified IPC session did not register its endpoint");
}

async function callLegacyIpc(record, args, cwd) {
  const socket = net.createConnection(record.endpoint);
  try {
    await once(socket, "connect");
    const lines = createInterface({ input: socket });
    const reply = once(lines, "line");
    socket.setTimeout(5_000, () => socket.destroy(new Error("IPC did not respond")));
    socket.write(JSON.stringify({ v: 1, token: record.token, tool: "apply_edits", arguments: args, cwd }) + "\n");
    const [line] = await reply;
    return JSON.parse(line);
  } finally {
    socket.destroy();
  }
}

export async function unifiedExecutionPermissions({ binary, McpClient, runBin, makeTmpDir }) {
  const cwd = makeTmpDir("tool-permission");
  const ipcDir = path.join(cwd, "ipc");
  fs.mkdirSync(ipcDir);
  const env = {
    AGYRS_IPC_DIR: ipcDir,
    AGYRS_READ_ONLY_DIRS: "",
    AGYRS_WRITABLE_DIRS: "",
    AGYRS_NO_IPC: "",
  };
  const client = new McpClient(binary, ["mcp", "--workspace", cwd, "--ipc", "--tools", "apply_edits,log_read"], env);
  const base = { cwd, edits: [{ path: "proof.txt", create: "verified" }] };
  const proof = path.join(cwd, "proof.txt");
  try {
    await client.init();
    const names = (await client.request("tools/list")).result.tools.map((tool) => tool.name);
    assert.deepEqual(names, ["apply_edits", "log_read"]);
    for (const toolName of ["apply_edits", "agyrs_agyrs_apply_edits"]) {
      for (const options of [{ verify: "echo checked" }, { verify: { command: "echo checked" } }, { verify_cwd: "." }]) {
        const out = await client.callTool(toolName, { ...base, ...options });
        assert.equal(out.isError, true);
        assert.match(out.text, /\[effects: none\]/);
        assert.equal(fs.existsSync(proof), false);
      }
    }
    for (const toolName of ["apply_edits", "agyrs_agyrs_apply_edits"]) {
      const dry = await client.callTool(toolName, { ...base, dry_run: true, verify: "echo checked" });
      assert.equal(dry.isError, false, dry.text);
      assert.equal(fs.existsSync(proof), false);
    }
    for (const shellTool of ["log_read", "agyrs_agyrs_log_read"]) {
      const logRead = await client.callTool(shellTool, { log_id: "log-missing" });
      assert.equal(logRead.isError, true, logRead.text);
      const payload = JSON.parse(logRead.text);
      assert.equal(payload.error_code, "LOG_NOT_FOUND");
      assert.equal(payload.log_id, "log-missing");
    }
    for (const disabledShell of ["exec", "agyrs_agyrs_exec"]) {
      const denied = await client.callTool(disabledShell, {});
      assert.equal(denied.isError, true, denied.text);
      assert.match(denied.text, /MCP error -32602: Tool .* not found/);
    }

    const input = JSON.stringify(base);
    for (const flags of [["--profile", "code"], ["--tools", "apply_edits"]]) {
      const out = runBin([...flags, "apply", "--json-stdin", "--verify", "echo checked", "--no-ipc"], { cwd, input });
      assert.equal(out.status, 1);
      assert.match(out.stderr + out.stdout, /\[effects: none\]/);
      assert.equal(fs.existsSync(proof), false);
    }
    // MCP host surface switches passed AFTER `apply` are usage errors (exit 2), not silently swallowed as host flags.
    for (const badFlags of [["--read-only"], ["--profile", "code"], ["--tools", "apply_edits"]]) {
      const bad = runBin(["apply", ...badFlags, "--json-stdin", "--no-ipc"], { cwd, input });
      assert.equal(bad.status, 2, `expected exit 2 for apply ${badFlags.join(" ")}, got ${bad.status}: ${bad.stderr}`);
      assert.equal(fs.existsSync(proof), false);
    }
    const preview = runBin(["--profile", "code", "apply", "--json-stdin", "--dry-run", "--verify", "echo checked"], { cwd, input });
    assert.equal(preview.status, 0, preview.stderr);
    const verifyCli = runBin(["--profile", "code", "verify", "--", "echo checked"], { cwd });
    assert.equal(verifyCli.status, 1);
    assert.match(verifyCli.stderr + verifyCli.stdout, /\[effects: none\]/);
    const record = await findSession(ipcDir);
    const ipc = await callLegacyIpc(record, { ...base, verify: "echo checked" }, cwd);
    assert.equal(ipc.is_error, true);
    assert.match(ipc.text, /\[effects: none\]/);
    const forwarded = runBin(["apply", "--json-stdin", "--verify", "echo checked"], { cwd, input, env });
    assert.equal(forwarded.status, 1);
    assert.match(forwarded.stderr + forwarded.stdout, /\[effects: none\]/);
    assert.equal(fs.existsSync(proof), false);
    const write = await client.callTool("apply_edits", base);
    assert.equal(write.isError, false, write.text);
    assert.equal(fs.readFileSync(proof, "utf8"), "verified");
    return { ok: true };
  } finally {
    await client.close();
    fs.rmSync(cwd, { recursive: true, force: true });
  }
}
