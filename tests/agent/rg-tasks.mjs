import { isDeepStrictEqual } from 'node:util';

// -m limits matching records. CountMatches prints the number of hits in them.
// A binary quit returns from SummarySink::finish before the include-zero check.
const trace = [
  'CountMatches',
  ['Convert', '642f7800330d0a', 0],
  ['Quit', '', 1],
  ['None', '642f78003400', 0],
];

function checkTrace(answer) {
  if (typeof answer !== 'string') return false;
  const line = answer.trimEnd().split(/\r\n?|\n/).at(-1);
  try {
    return isDeepStrictEqual(JSON.parse(line), trace);
  } catch {
    return false;
  }
}

// Each entry specifies the expected multiplicity and a complete source line.
// Only @ marks a field. The builder method and its parameter keep their names.
const fieldLines = {
  'crates/core/flags/lowargs.rs': [
    [1, '    pub(crate) @: bool,'],
  ],
  'crates/core/flags/defs.rs': [
    [1, '            args.@ = false;'],
    [1, '        args.@ = true;'],
    [2, '    assert_eq!(false, args.@);'],
    [3, '    assert_eq!(true, args.@);'],
  ],
  'crates/core/flags/hiargs.rs': [
    [1, '    @: bool,'],
    [1, '            @: low.@,'],
    [1, '            .stop_on_nonmatch(self.@);'],
  ],
  'crates/searcher/src/searcher/mod.rs': [
    [1, '    @: bool,'],
    [1, '            @: false,'],
    [1, '        self.config.@ = stop_on_nonmatch;'],
    [1, '        self.config.@'],
  ],
  'crates/searcher/src/searcher/core.rs': [
    [1, '            if self.config.@ && !success && self.has_matched {'],
    [1, '            if self.config.@ && self.has_matched {'],
    [1, '        if self.config.@ && self.has_matched {'],
  ],
};

function expectedRename(files) {
  const result = {};
  for (const [path, sites] of Object.entries(fieldLines)) {
    const source = files[path];
    if (typeof source !== 'string') throw new Error('Missing source: ' + path);
    const edits = new Map(sites.map(([count, line]) => [
      line.replaceAll('@', 'stop_on_nonmatch'),
      { count, replacement: line.replaceAll('@', 'stop_after_match_run') },
    ]));
    result[path] = source.replace(/^[^\r\n]+/gm, line => {
      const edit = edits.get(line);
      if (!edit) return line;
      edit.count--;
      return edit.replacement;
    });
    for (const [line, { count }] of edits) {
      if (count !== 0) {
        throw new Error('Unexpected source in ' + path + ' at ' + line.trim());
      }
    }
  }
  return result;
}

export const rgTasks = [
  {
    id: 'rg_nul_summary_trace',
    repo: 'rg',
    allowed: [],
    prompt: String.raw`一个脚本用 ripgrep 统计命中次数。同一份数据，直接指定文件、改传目录或调换两个选项的顺序，脚本收到的字节会有什么不同？请根据源码追踪参数解析、搜索和汇总输出的过程，确定每次调用的标准输出和退出码。

假设在 Linux 上，标准输出接管道，无额外配置、忽略规则或读写错误。相对目录 d 里只有普通文件 d/x，全部内容为 ASCII 字节序列 hit hit\x00hit\r\nhit\x00，其中 \x00 是一个 NUL，\r\n 是 CRLF，没有其他字节。
三次调用都以 rg --no-mmap -j1 -H --null -c -o --include-zero -m2 开头，后续参数如下。
A  --null-data --crlf hit d/x
B  --null-data --crlf hit d
C  --crlf --null-data hit d

答案最后一个非空行只写一行 JSON 数组，格式为 [共同的汇总类型,A的结果,B的结果,C的结果]。汇总类型写 SummaryKind 的变体名。每个结果是 [行缓冲区的二进制检测策略,标准输出,退出码]。策略写 line_buffer 中 BinaryDetection 的变体名，所有变体名均用保留源码大小写的字符串，不带路径或参数。标准输出写全部字节的连续小写十六进制字符串，每字节两位，无前缀，空输出写 ""。退出码用整数。不要修改文件。`,
    check: checkTrace,
  },
  {
    id: 'rg_stop_after_match_run',
    repo: 'rg',
    allowed: Object.keys(fieldLines),
    prompt: `--stop-on-nonmatch 要在已经命中过一段连续记录之后，遇到不匹配的记录才停止。为让内部配置名体现这个条件，请把命令行层 LowArgs、HiArgs 和 grep-searcher 搜索器 Config 中的布尔字段 stop_on_nonmatch 统一改名为 stop_after_match_run。

只改这三个字段的声明、初始化和所有读写处的字段标识符，包括其他选项对它的重置、单元测试里的字段访问和各条搜索路径里的判断。范围仅限 crates/core/flags/ 下的 lowargs.rs、defs.rs、hiargs.rs 和 crates/searcher/src/searcher/ 下的 mod.rs、core.rs。

保留所有方法名和调用中的方法名、形参及其引用、测试名、命令行选项、注释和字符串。除上述字段标识符外，所有文件的其他字节必须原样保留，包括空白、换行和文件末尾。`,
    expected: expectedRename,
  },
];
