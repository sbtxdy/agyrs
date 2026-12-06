import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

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

export async function s10Audit20261201(client, { makeTmpDir, writeFile, runBin }) {
  const dir = makeTmpDir("audit-2026-12-01");
  try {
    // #1 + NF1 + #10 + #19: diff_impact constructors/noise-skip/untracked + search git diff + snapshot split
    const repoA = path.join(dir, "repo-a");
    const gitA = initGitRepo(repoA);
    writeFile(
      repoA,
      "src/lib.rs",
      "pub struct Config { pub name: String }\nimpl Config {\n    pub fn new(name: &str) -> Self { Self { name: name.into() } }\n    pub fn default() -> Self { Self::new(\"x\") }\n}\n",
    );
    writeFile(repoA, "src/app.rs", "use crate::Config;\npub fn boot() -> Config { Config::new(\"prod\") }\n");
    writeFile(repoA, "store.py", "class Store:\n    def __init__(self, url):\n        self.url = url\n");
    writeFile(repoA, "use_store.py", "from store import Store\ns = Store(\"db\")\n");
    writeFile(repoA, "svc.ts", "export class Service {\n  constructor(id: string) {}\n}\n");
    writeFile(repoA, "use_svc.ts", "import { Service } from './svc';\nexport const s = new Service('a');\n");
    gitA(["add", "."]);
    gitA(["commit", "-m", "init"]);

    writeFile(
      repoA,
      "src/lib.rs",
      "pub struct Config { pub name: String, pub id: u32 }\nimpl Config {\n    pub fn new(name: &str, id: u32) -> Self { Self { name: name.into(), id } }\n    pub fn default(id: u32) -> Self { Self::new(\"x\", id) }\n}\n",
    );
    writeFile(repoA, "store.py", "class Store:\n    def __init__(self, url, timeout):\n        self.url = url\n");
    writeFile(repoA, "svc.ts", "export class Service {\n  constructor(id: string, retries: number) {}\n}\n");
    writeFile(repoA, "src/newmod.rs", "pub fn brand_new_helper(v: i32) -> i32 { v + 1 }\n");

    const di = await client.callTool("diff_impact", { cwd: repoA });
    assert.equal(di.isError, false, di.text);
    assert.ok(di.text.includes("src/app.rs"), `missing Rust Config::new caller:\n${di.text}`);
    assert.ok(di.text.includes("use_store.py"), `missing Python Store.__init__ caller:\n${di.text}`);
    assert.ok(di.text.includes("use_svc.ts"), `missing TS Service.constructor caller:\n${di.text}`);
    assert.ok(di.text.includes("[skipped: noise name]"), `missing noise skip marker:\n${di.text}`);
    assert.ok(di.text.includes("src/newmod.rs") && di.text.includes("brand_new_helper"), `missing untracked symbol:\n${di.text}`);

    // #10: batch_search type="git" diff on dirty repo
    const gitDiff = await client.callTool("batch_search", {
      cwd: repoA,
      queries: [{ type: "git", pattern: "diff -- src/lib.rs" }],
    });
    assert.equal(gitDiff.isError, false, gitDiff.text);
    assert.ok(gitDiff.text.includes("diff --git") && gitDiff.text.includes("id: u32"), gitDiff.text);

    // #19: snapshot splits Modified vs Untracked
    const snap = runBin(["snapshot", repoA], { cwd: dir });
    assert.equal(snap.status, 0, snap.stderr);
    assert.ok(snap.stdout.includes("Modified (3):") && snap.stdout.includes("Untracked (1):"), snap.stdout);

    // #2 + #16 + #17: Rust qualified-path dep_graph + focus-scoped cycles order + cross-cwd abs path
    const repoB = path.join(dir, "repo-b");
    const gitB = initGitRepo(repoB);
    writeFile(repoB, "Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    writeFile(repoB, "src/lib.rs", "pub mod paths;\npub mod caller;\npub mod cyc_a;\npub mod cyc_b;\n");
    writeFile(repoB, "src/paths.rs", "pub fn normalize() {}\n");
    writeFile(repoB, "src/caller.rs", "pub fn run() { crate::paths::normalize(); }\n");
    writeFile(repoB, "src/cyc_a.rs", "use crate::cyc_b::b;\npub fn a() { b(); }\n");
    writeFile(repoB, "src/cyc_b.rs", "use crate::cyc_a::a;\npub fn b() { a(); }\n");
    gitB(["add", "."]);
    gitB(["commit", "-m", "init"]);

    const dg = await client.callTool("dep_graph", {
      cwd: repoA,
      paths: [path.join(repoB, "src/paths.rs")],
      direction: "rdeps",
      detect_cycles: true,
    });
    assert.equal(dg.isError, false, dg.text);
    assert.ok(dg.text.includes("src/caller.rs"), `missing qualified-path rdep:\n${dg.text}`);
    assert.ok(!dg.text.includes("cyc_a.rs"), `unrelated cycle leaked into rdeps:\n${dg.text}`);

    const dgCyc = await client.callTool("dep_graph", {
      cwd: repoB,
      paths: ["src/cyc_a.rs"],
      direction: "both",
      detect_cycles: true,
    });
    assert.equal(dgCyc.isError, false, dgCyc.text);
    const focusIdx = dgCyc.text.indexOf("## Focus Nodes");
    const cyclesIdx = dgCyc.text.indexOf("## Cycles");
    assert.ok(focusIdx >= 0 && cyclesIdx > focusIdx, `Focus must precede Cycles:\n${dgCyc.text}`);

    // #3 + NF3 + #8 + #9 + #13: quick_outline
    const outDir = path.join(dir, "outline-case");
    writeFile(
      outDir,
      "attrs.rs",
      "#[derive(Debug)]\npub struct Item { pub id: u32 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn it_works() {}\n}\n",
    );
    writeFile(
      outDir,
      "ctrl.ts",
      "@Controller('users')\nexport class UsersCtrl {\n  @Get(':id')\n  findOne() { return 1; }\n}\nfunction a() {}\nconst b = 1;\nclass C {}\nexport { a, b as bee, C };\nfunction App() {}\nexport default App;\n",
    );
    writeFile(outDir, "cjs.js", "function helper() {}\nmodule.exports = { helper, inlineFn() { return 1; } };\nexports.ping = () => 1;\n");
    writeFile(outDir, "vars.go", "package demo\nvar ErrNotFound = \"nf\"\nconst Max = 10\n");
    writeFile(outDir, "cfg.py", "API_URL = 'https://example.com'\nTIMEOUT: int = 5\n");

    const outAll = await client.callTool("quick_outline", {
      cwd: outDir,
      paths: ["attrs.rs", "ctrl.ts", "vars.go", "cfg.py"],
    });
    assert.equal(outAll.isError, false, outAll.text);
    assert.ok(outAll.text.includes("L1-L2") && outAll.text.includes("#[derive(Debug)]"), outAll.text);
    assert.ok(outAll.text.includes("L4-L8") && outAll.text.includes("#[cfg(test)]"), outAll.text);
    assert.ok(outAll.text.includes("#[test]") && outAll.text.includes("@Get(':id')"), outAll.text);
    assert.ok(outAll.text.includes("ErrNotFound") && outAll.text.includes("API_URL") && outAll.text.includes("TIMEOUT"), outAll.text);

    const outExp = await client.callTool("quick_outline", {
      cwd: outDir,
      paths: ["ctrl.ts", "cjs.js"],
      exported_only: true,
    });
    assert.equal(outExp.isError, false, outExp.text);
    assert.ok(outExp.text.includes("a") && outExp.text.includes("App") && !outExp.text.includes("[default] default"), outExp.text);
    assert.ok(outExp.text.includes("helper") && outExp.text.includes("inlineFn") && outExp.text.includes("ping"), outExp.text);

    const bigLines = Array.from({ length: 140 }, (_, i) => `    let v${i} = ${i};`).join("\n");
    const gap = "\n\n\n\n\n// separator between independent body blocks\n\n\n\n\n";
    writeFile(
      outDir,
      "pack.rs",
      `pub fn huge_fn() {\n${bigLines}\n}${gap}pub fn small_tail() -> i32 { 7 }\n`,
    );
    const outBody = await client.callTool("read_slices", {
      cwd: outDir,
      slices: [{ path: "pack.rs", symbol: "small_tail" }],
      max_chars: 1200,
    });
    assert.equal(outBody.isError, false, outBody.text);
    assert.ok(outBody.text.includes("pub fn small_tail() -> i32 { 7 }"), outBody.text);

    // #4 + #5 + #15 + #18 + NF2: batch_search external path, path+glob, mixed encoding, content truncation dist
    const extDir = path.join(dir, "ext-search");
    writeFile(extDir, "src/a/mod.rs", "pub fn ping() {}\n");
    writeFile(extDir, "src/b/mod.rs", "pub fn ping() {}\n");
    writeFile(extDir, "src/ignored/skip.ts", "export const greet = 1;\n");
    writeFile(extDir, "src/keep/ok.ts", "export const greet = 2;\n");

    const extSearch = await client.callTool("batch_search", {
      cwd: repoA,
      queries: [
        { type: "text", pattern: "ping", path: extDir, output_mode: "files_with_matches" },
      ],
    });
    assert.equal(extSearch.isError, false, extSearch.text);
    assert.ok(extSearch.text.includes("[Base:") && extSearch.text.includes("a/mod.rs") && extSearch.text.includes("b/mod.rs"), extSearch.text);

    const pathGlob = await client.callTool("batch_search", {
      cwd: extDir,
      queries: [
        { type: "text", pattern: "greet", path: "src", glob: "src/**/*.ts,!src/ignored/" },
      ],
    });
    assert.equal(pathGlob.isError, false, pathGlob.text);
    assert.ok(pathGlob.text.includes("keep/ok.ts") && !pathGlob.text.includes("ignored/skip.ts"), pathGlob.text);

    const encDir = path.join(dir, "mixed-enc");
    fs.mkdirSync(encDir, { recursive: true });
    writeFile(encDir, "utf8.txt", "中文 login utf8\n");
    fs.writeFileSync(
      path.join(encDir, "utf8_bom.txt"),
      Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from("中文 login utf8bom\n", "utf8")]),
    );
    fs.writeFileSync(
      path.join(encDir, "utf16.txt"),
      Buffer.concat([Buffer.from([0xff, 0xfe]), Buffer.from("中文 login utf16\n", "utf16le")]),
    );
    fs.writeFileSync(
      path.join(encDir, "gbk.txt"),
      Buffer.concat([Buffer.from([0xd6, 0xd0, 0xce, 0xc4]), Buffer.from(" login gbk\n", "ascii")]),
    );
    // GBK bytes for "前一小时" (0xC7 0xB0 0xD2 0xBB 0xD0 0xA1 0xCA 0xB1) are also valid UTF-8!
    fs.writeFileSync(
      path.join(encDir, "gbk_ambig.txt"),
      Buffer.from([0xc7, 0xb0, 0xd2, 0xbb, 0xd0, 0xa1, 0xca, 0xb1, 0x0a]),
    );
    const encRes = await client.callTool("batch_search", {
      cwd: encDir,
      queries: [
        { type: "text", pattern: "中文", encoding: "auto" },
        { type: "text", pattern: "中文", encoding: "gb18030" },
        { type: "text", pattern: "前一小时", encoding: "gb18030" },
      ],
    });
    assert.equal(encRes.isError, false, encRes.text);
    assert.ok(!encRes.text.includes("incomplete scan"), encRes.text);
    const q1Sec = encRes.text.split("## Query 2")[0] ?? "";
    const q2Sec = (encRes.text.split("## Query 2")[1] ?? "").split("## Query 3")[0] ?? "";
    const q3Sec = encRes.text.split("## Query 3")[1] ?? "";
    assert.ok(
      q1Sec.includes("utf8.txt") && q1Sec.includes("utf8_bom.txt") && q1Sec.includes("utf16.txt") && q1Sec.includes("gbk.txt"),
      `auto query missed files:\n${q1Sec}`,
    );
    assert.ok(
      q2Sec.includes("utf8_bom.txt") && q2Sec.includes("utf16.txt") && q2Sec.includes("gbk.txt"),
      `gb18030 query missed BOM/GBK files:\n${q2Sec}`,
    );
    assert.ok(q3Sec.includes("gbk_ambig.txt"), `gb18030 failed on UTF-8-valid GBK word:\n${q3Sec}`);

    const distDir = path.join(dir, "dist-search");
    for (let i = 0; i < 6; i++) {
      writeFile(distDir, `crates/alpha/f${i}.rs`, "const TOKEN: i32 = 1;\n");
      writeFile(distDir, `crates/beta/f${i}.rs`, "const TOKEN: i32 = 1;\n");
    }
    const distRes = await client.callTool("batch_search", {
      cwd: distDir,
      queries: [{ type: "text", pattern: "TOKEN", max_results: 2 }],
    });
    assert.equal(distRes.isError, false, distRes.text);
    assert.ok(distRes.text.includes("files total") && distRes.text.includes("omitted dirs"), distRes.text);

    // #6 + #7 + #12: apply_edits unknown param, regex \1, EOF no-newline, startLine-only, multi-hunk hint
    const edDir = path.join(dir, "edits-case");
    writeFile(edDir, "a.txt", "a = 1\nb = 2");
    const unk = await client.callTool("apply_edits", {
      cwd: edDir,
      dryRun: true,
      edits: [{ path: "a.txt", hunks: [{ target: "a = 1", replacement: "a = 9" }] }],
    });
    assert.equal(unk.isError, true, unk.text);
    assert.ok(unk.text.includes("dry_run") && unk.text.includes("[effects: none]"), unk.text);
    assert.equal(fs.readFileSync(path.join(edDir, "a.txt"), "utf8"), "a = 1\nb = 2");

    const eofDiag = await client.callTool("apply_edits", {
      cwd: edDir,
      edits: [{ path: "a.txt", hunks: [{ target: "b = 2\n", replacement: "b = 3\n" }] }],
    });
    assert.equal(eofDiag.isError, true, eofDiag.text);
    assert.ok(eofDiag.text.includes("trailing newline"), eofDiag.text);

    writeFile(edDir, "dup.js", "const a = 1;\n  x = 1;\nconst b = 2;\nconst c = 3;\n  x = 1;\n");
    const disamb = await client.callTool("apply_edits", {
      cwd: edDir,
      edits: [
        {
          path: "dup.js",
          hunks: [
            { target: "  x = 1;", replacement: "  x = 2;", start_line: 2 },
            { target: "const (b) = (2);", replacement: "let \\1 = \\2 * 2;", regex: true },
          ],
        },
      ],
    });
    assert.equal(disamb.isError, false, disamb.text);
    const dupAfter = fs.readFileSync(path.join(edDir, "dup.js"), "utf8");
    assert.ok(dupAfter.includes("  x = 2;\nlet b = 2 * 2;") && dupAfter.endsWith("  x = 1;\n"), dupAfter);

    const multiHint = await client.callTool("apply_edits", {
      cwd: edDir,
      edits: [
        {
          path: "dup.js",
          hunks: [
            { target: "const a = 1;", replacement: "const alpha = 1;" },
            { target: "const alpha = 1;", replacement: "const beta = 1;" },
          ],
        },
      ],
    });
    assert.equal(multiHint.isError, true, multiHint.text);
    assert.ok(multiHint.text.includes("original file content"), multiHint.text);

    // #11 + #14: verify short output retention & Windows MSYS /d/... CLI path
    const vShort = runBin(["verify", "node", "-e", "console.log('line1\\nline2\\nline3\\nline4')"], { cwd: dir });
    assert.equal(vShort.status, 0, vShort.stderr);
    assert.ok(vShort.stdout.includes("line1") && vShort.stdout.includes("line4"), vShort.stdout);

    const msysFile = toMsysPath(path.join(outDir, "attrs.rs"));
    const msysOut = runBin(["outline", msysFile], { cwd: dir });
    assert.equal(msysOut.status, 0, msysOut.stderr);
    assert.ok(msysOut.stdout.includes("Item") && msysOut.stdout.includes("it_works"), msysOut.stdout);
    const msysSnap = runBin(["snapshot", toMsysPath(repoA)], { cwd: dir });
    assert.equal(msysSnap.status, 0, msysSnap.stderr);
    assert.ok(msysSnap.stdout.includes("Untracked (1):"), msysSnap.stdout);

    // Drive-relative paths must be rejected in apply_edits (never resolve to drive root).
    for (const badPath of ["/src/index.ts", "D:foo.txt"]) {
      const drvRes = await client.callTool("apply_edits", {
        cwd: edDir,
        dry_run: true,
        edits: [{ path: badPath, create: "x\n" }],
      });
      assert.equal(drvRes.isError, true, `expected drive-relative rejection for ${badPath}: ${drvRes.text}`);
    }

    // Deep-audit regressions: LIFO dir rollback, regex Windows path preservation, endTarget reindent
    const deepEd = path.join(dir, "deep-edits");
    writeFile(deepEd, "config", "ORIGINAL_CONFIG=1\n");
    const rbRes = await client.callTool("apply_edits", {
      cwd: deepEd,
      edits: [
        { path: "config", delete: true },
        { path: "config/default.toml", create: "k = 1\n" },
        { path: "missing_trigger.txt", hunks: [{ target: "nope", replacement: "x" }] },
      ],
    });
    assert.equal(rbRes.isError, true, rbRes.text);
    assert.equal(fs.readFileSync(path.join(deepEd, "config"), "utf8"), "ORIGINAL_CONFIG=1\n");

    writeFile(deepEd, "winpath.js", "var dataDir = 1;\n");
    const rxRes = await client.callTool("apply_edits", {
      cwd: deepEd,
      edits: [
        {
          path: "winpath.js",
          hunks: [
            {
              target: "var (\\w+) = (\\d+);",
              replacement: "const $1 = \"C:\\\\2026\\\\data\";",
              regex: true,
            },
          ],
        },
      ],
    });
    assert.equal(rxRes.isError, false, rxRes.text);
    assert.equal(
      fs.readFileSync(path.join(deepEd, "winpath.js"), "utf8"),
      "const dataDir = \"C:\\\\2026\\\\data\";\n",
    );

    writeFile(deepEd, "indented.py", "def run():\n    if True:\n        x = 1\n        y = 2\n        return x + y\n");
    const endInd = await client.callTool("apply_edits", {
      cwd: deepEd,
      edits: [
        {
          path: "indented.py",
          hunks: [
            {
              target: "x = 1",
              end_target: "y = 2",
              replacement: "x = 10\ny = 20",
              ignore_indentation: true,
            },
          ],
        },
      ],
    });
    assert.equal(endInd.isError, false, endInd.text);
    assert.ok(
      fs.readFileSync(path.join(deepEd, "indented.py"), "utf8").includes("        x = 10\n        y = 20\n"),
    );

    // Deep-audit outline signatures with #[cfg(...)] + 25 doc lines
    const docs25 = Array.from({ length: 25 }, (_, i) => `/// Doc line ${i + 1}`).join("\n");
    writeFile(outDir, "longdoc.rs", `#[cfg(feature = "x")]\n${docs25}\npub fn real_api(v: u32) -> u32 {\n    v + 1\n}\n`);
    const sigDoc = await client.callTool("quick_outline", {
      cwd: outDir,
      paths: ["longdoc.rs"],
      signatures: true,
    });
    assert.equal(sigDoc.isError, false, sigDoc.text);
    assert.ok(sigDoc.text.includes("pub fn real_api(v: u32) -> u32"), sigDoc.text);

    // Deep-audit diff_impact TS generic extends { ... } + dep_graph subproject cwd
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
    const diGen = await client.callTool("diff_impact", { cwd: mono });
    assert.equal(diGen.isError, false, diGen.text);
    assert.ok(diGen.text.includes("SIG CHANGED") && diGen.text.includes("frontend/src/main.ts"), diGen.text);

    const dgSub = await client.callTool("dep_graph", {
      cwd: path.join(mono, "frontend"),
      paths: ["src/main.ts"],
      direction: "deps",
    });
    assert.equal(dgSub.isError, false, dgSub.text);
    assert.ok(dgSub.text.includes("src/util.ts") && !dgSub.text.includes("External: @/util"), dgSub.text);

    return { ok: true };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}
