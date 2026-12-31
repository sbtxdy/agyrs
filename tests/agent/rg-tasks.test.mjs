import assert from 'node:assert/strict';
import { test } from 'node:test';
import { rgTasks } from './rg-tasks.mjs';

const [trace, rename] = rgTasks;

test('只接受最后一个非空行中完整、精确的 JSON 结果', () => {
  assert.deepEqual(trace.allowed, []);
  const hex = text => Buffer.from(text).toString('hex');
  const a = ['Convert', hex('d/x\x003\r\n'), 0];
  const b = ['Quit', '', 1];
  const c = ['None', hex('d/x\x004\x00'), 0];
  const answer = JSON.stringify(['CountMatches', a, b, c]);
  assert.equal(trace.check('分析过程\r\n' + answer + '\r\n\n'), true);
  for (const wrong of [
    null, '', '[]', '答案 ' + answer, answer + '\n补充', answer + 'x',
    answer.replace('CountMatches', 'Count'),
    answer.replace(a[1], hex('d/x\x002\r\n')),
    answer.replace(a[1], hex('d/x\x003\n')),
    answer.replace('"",1', '"642f7800300d0a",1'),
    answer.replace('"",1', '"","1"'),
    JSON.stringify(['CountMatches', a, c, b]),
    JSON.stringify(['CountMatches', a, b, c, null]),
  ]) assert.equal(trace.check(wrong), false, String(wrong));
});

function fixture(field) {
  return {
    'crates/core/flags/lowargs.rs': `\uFEFF// 保留 BOM\r\n    pub(crate) ${field}: bool,\r\n`,
    'crates/core/flags/defs.rs': `            args.${field} = false;
        args.${field} = true;
fn test_stop_on_nonmatch() {
    assert_eq!(false, args.${field});
    assert_eq!(true, args.${field});
    assert_eq!(false, args.${field});
    assert_eq!(true, args.${field});
    assert_eq!(true, args.${field});
    let flag = "--stop-on-nonmatch";
}`,
    'crates/core/flags/hiargs.rs': `    ${field}: bool,
            ${field}: low.${field},
            .stop_on_nonmatch(self.${field});
`,
    'crates/searcher/src/searcher/mod.rs': `    ${field}: bool,
            ${field}: false,
    pub fn stop_on_nonmatch(
        stop_on_nonmatch: bool,
        self.config.${field} = stop_on_nonmatch;
    pub fn stop_on_nonmatch(&self) -> bool {
        self.config.${field}`,
    'crates/searcher/src/searcher/core.rs': `// self.config.stop_on_nonmatch
            if self.config.${field} && !success && self.has_matched {
            if self.config.${field} && self.has_matched {
        if self.config.${field} && self.has_matched {
`,
  };
}

test('只改五个文件的字段，保留同名方法、形参、测试名和其余字节', () => {
  const files = Object.freeze({
    ...fixture('stop_on_nonmatch'),
    'tests/feature.rs': 'rgtest!(stop_on_nonmatch, ...);',
  });
  const expected = fixture('stop_after_match_run');
  assert.deepEqual([...rename.allowed].sort(), Object.keys(expected).sort());
  assert.deepEqual(rename.expected(files), expected);
});

test('缺文件、漏掉重置分支或多出替换位置时拒绝生成基准', () => {
  const files = fixture('stop_on_nonmatch');
  const path = 'crates/core/flags/defs.rs';
  const missingReset = files[path].slice(files[path].indexOf('\n') + 1);
  for (const source of [undefined, missingReset, files[path] + '\n' + files[path]]) {
    assert.throws(() => rename.expected({ ...files, [path]: source }), /defs\.rs/);
  }
});
