import { isDeepStrictEqual } from "node:util";

// 按源码顺序分别是类声明、静态属性声明、函数声明、局部常量声明、类引用、属性引用、局部调用。
// 2020 格式将类型序号加一后左移 8 位。属性 run 按 member 编码，局部 run 按 function 编码。
const classifications = [
  ["src/services/classifier.ts", [11, null, null, null, 11, null, null]],
  ["src/services/classifier2020.ts", [257, 3083, 2817, 2857, 256, 3082, 2856]],
];

function checkClassifications(answer) {
  if (typeof answer !== "string") return false;
  const lastLine = answer.trimEnd().split(/\r\n?|\n/).at(-1);
  try {
    return isDeepStrictEqual(JSON.parse(lastLine), classifications);
  } catch {
    return false;
  }
}

// 只匹配绑定到这两个导出函数的源码片段。同一行还可能有同名回调。
const directorySites = {
  "src/compiler/checker.ts": {
    "    getCommonSourceDirectoryOfConfig,": 1,
    "getCommonSourceDirectoryOfConfig(redirect.commandLine,": 1,
  },
  "src/compiler/emitter.ts": {
    "export function getCommonSourceDirectory(": 1,
    "export function getCommonSourceDirectoryOfConfig(": 1,
    "return getCommonSourceDirectory(": 1,
    "getCommonSourceDirectoryOfConfig(configFile, ignoreCase)": 4,
  },
  "src/compiler/moduleNameResolver.ts": {
    "    getCommonSourceDirectory,": 1,
    "toAbsolutePath(getCommonSourceDirectory(state.compilerOptions,": 2,
  },
  "src/compiler/program.ts": {
    "getCommonSourceDirectory as ts_getCommonSourceDirectory,": 1,
    "    getCommonSourceDirectoryOfConfig,": 1,
    "getCommonSourceDirectoryOfConfig(parsedRef.commandLine,": 1,
    "getCommonSourceDirectoryOfConfig(resolvedRef.commandLine,": 1,
    "commonSourceDirectory = ts_getCommonSourceDirectory(": 1,
  },
  "src/compiler/utilities.ts": {
    "    getCommonSourceDirectory,": 1,
    "getNormalizedAbsolutePath(getCommonSourceDirectory(options,": 1,
  },
  "src/server/project.ts": {
    "    getCommonSourceDirectoryOfConfig,": 1,
    "    getCommonSourceDirectoryOfConfig(": 1,
  },
};

function expectedDirectories(files) {
  const result = {};
  for (const [path, sites] of Object.entries(directorySites)) {
    let source = files[path];
    if (typeof source !== "string") throw new Error(`缺少源码 ${path}`);
    for (const [fragment, count] of Object.entries(sites)) {
      const parts = source.split(fragment);
      if (parts.length !== count + 1) {
        throw new Error(`${path} 中应有 ${count} 处 ${fragment}，实有 ${parts.length - 1} 处`);
      }
      source = parts.join(fragment.replaceAll("getCommonSourceDirectory", "computeCommonSourceDirectory"));
    }
    result[path] = source;
  }
  return result;
}

export const tsTasks = [
  {
    id: "ts_semantic_highlighting",
    repo: "ts",
    prompt: `两个编辑器客户端对同一文件请求语义高亮，结果不一致。请只读追踪 tsserver 的 encodedSemanticClassifications-full 请求。服务器处于完整语义模式，无插件，项目中只有下面这个用户文件 demo.ts，两个请求都覆盖全文。A 在 JSON 请求里传入数字 2020 作为 arguments.format，B 传入字符串 "2020"。请按服务器实际收到的值判断。

class Box { static readonly run: () => number = () => 1; }
function demo() { const run = Box.run; return run(); }

对每个请求，给出最终生成 spans 的分类器实现文件路径（相对仓库根目录，用 / 分隔），以及各标识符在 spans 三元组中的第三个数。按源码出现顺序取 Box、run、demo、run、Box、run、run，未返回的标识符填 null，不要填起点或长度。
最后一个非空行只写单行 JSON 数组，按 A、B 排列。每项也是数组，第一项是实现文件路径，第二项是含七个数字或 null 的数组。请勿修改文件。`,
    allowed: [],
    check: checkClassifications,
  },
  {
    id: "ts_common_source_directory",
    repo: "ts",
    prompt: `为区分计算公共源码目录的函数和读取已有目录的回调，请把 src/compiler/emitter.ts 的两个内部导出函数 getCommonSourceDirectory 和 getCommonSourceDirectoryOfConfig 分别改名为 computeCommonSourceDirectory 和 computeCommonSourceDirectoryOfConfig。同步更新绑定到这两个函数的具名导入和调用。program.ts 中的导入别名 ts_getCommonSourceDirectory 及其引用也统一改为 ts_computeCommonSourceDirectory。

只允许修改 ${Object.keys(directorySites).join("、")}。保留同名局部函数、参数、变量、对象成员和类型成员，保留 computeCommonSourceDirectoryOfFilenames。除指定标识符外，其他字节全部保持原样，包括导入顺序、注释、字符串、空白、换行和文件末尾。`,
    allowed: Object.keys(directorySites),
    expected: expectedDirectories,
  },
];
