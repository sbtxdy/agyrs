import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { buildIsolatedEnv } from "./sandbox-env.mjs";

export async function s12SchemaResourcesAndIpcBridge(client, { binary, stateDir, makeTmpDir, writeFile, runBin }) {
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
      host = spawn(binary, ["mcp", "--ipc"], {
        cwd: wsDir,
        env: buildIsolatedEnv(stateDir, { AGYRS_IPC_DIR: ipcDir }),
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
