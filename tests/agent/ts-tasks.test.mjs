import assert from "node:assert/strict";
import test from "node:test";
import { tsTasks } from "./ts-tasks.mjs";

const [highlight, rename] = tsTasks;

test("语义高亮只按末行 JSON 判分，区分格式、声明和引用", () => {
  assert.deepEqual(highlight.allowed, []);
  const original = ["src/services/classifier.ts", [11, null, null, null, 11, null, null]];
  const modern = ["src/services/classifier2020.ts", [257, 3083, 2817, 2857, 256, 3082, 2856]];
  const answer = JSON.stringify([original, modern]);
  assert.equal(highlight.check(`说明\r\n${answer}\r\n`), true);
  for (const wrong of [
    JSON.stringify([modern, modern]),
    answer.replace("3083", "3082"),
    answer.replace("null,", ""),
    answer.replace("2857", '"2857"'),
    answer.replace("classifier.ts", "services.ts"),
    JSON.stringify([original, modern, null]),
    `${answer}\n以上是结果`,
    `结果 ${answer}`,
    "",
    null,
  ]) {
    assert.equal(highlight.check(wrong), false, String(wrong));
  }
});

// 仅对目标绑定插值，保留与之同名的其他标识符及混合换行。
function snippets(name) {
  const config = `${name}OfConfig`;
  return {
    "src/compiler/checker.ts": `    ${config},\nconst otherRootDir = ${config}(redirect.commandLine, ignoreCase);`,
    "src/compiler/emitter.ts":
      `\uFEFF// getCommonSourceDirectory 中文\r\nexport function ${name}(options) {}\r\n` +
      `export function ${config}(configFile) { return ${name}(options); }\n` +
      `    const getCommonSourceDirectory = memoize(() => ${config}(configFile, ignoreCase));\r\n`.repeat(4) +
      `computeCommonSourceDirectoryOfFilenames(files);`,
    "src/compiler/moduleNameResolver.ts":
      `    ${name},\n` + `toAbsolutePath(${name}(state.compilerOptions, files));\n`.repeat(2),
    "src/compiler/program.ts": `    ${name} as ts_${name},
    ${config},
    function getCommonSourceDirectory() {
        commonSourceDirectory = ts_${name}(options);
    }
    ${config}(parsedRef.commandLine, true);
    ${config}(resolvedRef.commandLine, false);`,
    "src/compiler/utilities.ts": `    ${name},
    getCommonSourceDirectory: () => string,
    getNormalizedAbsolutePath(${name}(options, files));
    host.getCommonSourceDirectory();
    type Key = "getCommonSourceDirectory";`,
    "src/server/project.ts": `    ${config},\nconst getCommonSourceDirectory = () =>\n    ${config}(options);\n`,
  };
}

test("只返回六个改名文件的完整内容，保留别名规则和无关字节", () => {
  const files = Object.freeze({
    ...snippets("getCommonSourceDirectory"),
    "src/compiler/types.ts": "getCommonSourceDirectory(): string;",
  });
  const expected = snippets("computeCommonSourceDirectory");
  assert.deepEqual(rename.allowed, Object.keys(expected));
  assert.deepEqual(rename.expected(files), expected);
});

test("缺少文件或目标片段发生漂移时拒绝生成预期结果", () => {
  const files = snippets("getCommonSourceDirectory");
  const path = "src/compiler/program.ts";
  assert.throws(() => rename.expected({ ...files, [path]: undefined }), /program\.ts/);
  assert.throws(() => rename.expected({ ...files, [path]: files[path].repeat(2) }), /program\.ts/);
});
