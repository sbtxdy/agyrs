// Run with `node tests/phase3-shadow.mjs`. Requires rust-analyzer on PATH.
// Two stdio servers, one read-only fixture, no Cargo workspace or build.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual } from 'node:util';

const fixture = new URL('./phase3-shadow.rs', import.meta.url);
const root = new URL('./', fixture);
const disk = readFileSync(fixture);
const document = { uri: fixture.href };
const live = 'pub fn live() { let x = 1 }\n';
const insertion = 'pub fn test() { let y = 2 }\n';
const candidate = insertion + live;
assert.notEqual(disk.toString(), live);
assert.notEqual(disk.toString(), candidate);

async function withServer(run) {
  const server = spawn('rust-analyzer', [], {
    cwd: fileURLToPath(root), windowsHide: true, stdio: ['pipe', 'pipe', 'inherit'],
  });
  const closed = once(server, 'close');
  const timeout = setTimeout(() => server.kill(), 45000);
  let sequence = 0;
  let input = Buffer.alloc(0);
  const output = server.stdout[Symbol.asyncIterator]();

  function send(message) {
    const body = JSON.stringify({ jsonrpc: '2.0', ...message });
    server.stdin.write(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
  }

  async function receive() {
    for (;;) {
      const split = input.indexOf('\r\n\r\n');
      if (split >= 0) {
        const header = input.toString('ascii', 0, split);
        const length = Number(header.match(/Content-Length: *(\d+)/i)[1]);
        const end = split + 4 + length;
        if (input.length >= end) {
          const message = JSON.parse(input.toString('utf8', split + 4, end));
          input = input.subarray(end);
          return message;
        }
      }
      const chunk = await output.next();
      assert(!chunk.done, 'rust-analyzer exited or timed out');
      input = Buffer.concat([input, chunk.value]);
    }
  }

  // Requests are serialized per server. Diagnostics are pulled explicitly.
  async function request(method, params) {
    const id = ++sequence;
    send({ id, method, params });
    for (;;) {
      const message = await receive();
      if (message.method) {
        if (message.id != null) {
          send({ id: message.id, error: { code: -32601, message: message.method } });
        }
        continue;
      }
      assert.equal(message.id, id);
      if (message.error) throw new Error(`${method}: ${JSON.stringify(message.error)}`);
      return message.result;
    }
  }

  try {
    await once(server, 'spawn');
    const { serverInfo } = await request('initialize', {
      processId: process.pid, rootUri: root.href,
      capabilities: { textDocument: { diagnostic: {} } },
      initializationOptions: {
        linkedProjects: [{ crates: [{ root_module: fileURLToPath(fixture), edition: '2021', deps: [] }] }],
        cargo: { sysroot: null, buildScripts: { enable: false } },
        procMacro: { enable: false }, checkOnSave: false,
      },
    });
    console.log(serverInfo, 'pid', server.pid);
    send({ method: 'initialized', params: {} });
    send({ method: 'textDocument/didOpen', params: {
      textDocument: { ...document, languageId: 'rust', version: 1, text: live },
    } });
    function change(version, text) {
      send({ method: 'textDocument/didChange', params: {
        textDocument: { ...document, version }, contentChanges: [{ text }],
      } });
    }
    await run({ request, change });
    await request('shutdown', null);
    send({ method: 'exit' });
    server.stdin.end();
    assert.equal((await closed)[0], 0);
  } finally {
    clearTimeout(timeout);
    if (server.exitCode === null && !server.signalCode) server.kill();
    await closed;
  }
}

async function snapshot(client, text) {
  const params = { textDocument: document };
  assert.equal(await client.request('rust-analyzer/viewFileText', document), text);
  assert.deepEqual(readFileSync(fixture), disk);
  const { items } = await client.request('textDocument/diagnostic', params);
  return items.filter(item => item.severity === 1);
}

async function baselineOf(client) {
  for (let attempt = 0; attempt < 50; attempt++) {
    const errors = await snapshot(client, live);
    if (errors.length) return errors;
    await delay(100);
  }
  assert.fail('No baseline diagnostic after 5 seconds');
}

// Only whole-line insertions at the start are in scope. Consume each match once.
function classify(baseline, preview, prefix) {
  const offset = prefix.split('\n').length - 1;
  const added = [...preview];
  const existing = [];
  for (const previous of baseline) {
    const expected = structuredClone(previous);
    expected.range.start.line += offset;
    expected.range.end.line += offset;
    const index = added.findIndex(item => isDeepStrictEqual(item, expected));
    if (index !== -1) existing.push(...added.splice(index, 1));
  }
  return { existing, added };
}

await withServer(async original => {
  const baseline = await baselineOf(original);
  assert.equal(baseline.length, 1);
  assert.equal(baseline[0].code, 'syntax-error');
  assert.equal(baseline[0].range.start.line, 0);
  await withServer(async shadow => {
    assert.deepEqual(await baselineOf(shadow), baseline);
    shadow.change(2, candidate);
    const preview = await snapshot(shadow, candidate);
    const { existing, added } = classify(baseline, preview, insertion);
    assert.deepEqual(existing.map(item => item.range.start.line), [1]);
    assert.deepEqual(added, baseline); // New error occupies the old coordinates.
    console.log(JSON.stringify({ existing, added }));
    assert.deepEqual(await snapshot(original, live), baseline);
    shadow.change(3, live);
    assert.deepEqual(await snapshot(shadow, live), baseline);
  });
  assert.deepEqual(await snapshot(original, live), baseline);
});
assert.deepEqual(readFileSync(fixture), disk);
console.log('PASS: shadow restored, original text and diagnostics intact, disk byte-identical');
