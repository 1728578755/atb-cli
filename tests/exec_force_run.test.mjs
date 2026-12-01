// `exec --force-run` 的源码级契约守卫（反馈 P1-1）。
//
// 承诺的边界（只在代码里能验证的那部分）：
//   1. `--force-run` 缺省关闭，CLI 只在显式开启时把 `force_run` 放进 payload
//      （旧 daemon 的 ExecRequest 带 deny_unknown_fields，多带字段会 422）；
//   2. 不支持的主 frame 之外组合（--frame / --all-frames / --world isolated /
//      --monitor）在 CLI 本地就拒绝，且 daemon 侧有一份同样的复核（直连 API 的
//      调用方绕不过去）；
//   3. 执行通道复用扩展既有的 `cdp` 命令（Runtime.evaluate + awaitPromise +
//      returnByValue），不新增扩展命令、不重试、不抢焦点。
//
// 行为侧（真的打到浏览器）由 Rust 单元测试 + 真机验证覆盖；这里只锁源码不变式，
// 不做网络调用，也不起 daemon。
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, '..');
const read = (...parts) => readFileSync(join(ROOT, ...parts), 'utf8');

const stripComments = (text) =>
  text
    .replace(/\/\*[\s\S]*?\*\//g, '')
    .replace(/(^|[^:"'\\])\/\/[^\n]*/g, '$1');

const CLI_PAGE = stripComments(read('src', 'cli', 'cmd_page.rs'));
const ARGS = stripComments(read('src', 'cli', 'args.rs'));
const DTO = stripComments(read('src', 'server', 'dto.rs'));
const SERVER_EXEC = stripComments(read('src', 'server', 'exec.rs'));
const SCHEMA = stripComments(read('src', 'cli', 'cmd_schema.rs'));

test('ExecArgs 声明 --force-run 且缺省 false', () => {
  const match = /#\[arg\(long = "force-run"\)\][\s\S]{0,80}?pub\(crate\) force_run: bool/.exec(ARGS);
  assert.ok(match, 'ExecArgs 必须有 --force-run');
  // clap 的 bool flag 缺省即 false；出现 default_value / default_value_t 就说明语义被改过。
  assert.doesNotMatch(match[0], /default_value/, '--force-run 不能显式给默认值以外的语义');
});

test('CLI 只在显式 --force-run 时下发 force_run 字段', () => {
  const block = /if args\.force_run \{[\s\S]*?payload\["force_run"\] = json!\(true\);[\s\S]*?\n    \}/.exec(CLI_PAGE);
  assert.ok(block, 'cmd_exec 必须在显式开启时才写 payload.force_run');
  // 冲突组合必须在写字段之前被本地拒绝（exit 2），不能先打到 daemon。
  for (const flag of ['args.all_frames', 'args.frame.is_some()', 'eq_ignore_ascii_case("isolated")', 'args.monitor']) {
    assert.ok(CLI_PAGE.includes(flag), `本地预检应覆盖 ${flag}`);
  }
  assert.match(CLI_PAGE, /"unsupported_combination"/, '冲突组合必须用 unsupported_combination');
});

test('daemon DTO 接受 force_run（camelCase 兼容）且缺省 false', () => {
  const match = /#\[serde\(default, alias = "forceRun"\)\][\s\S]{0,40}?pub\(crate\) force_run: bool/.exec(DTO);
  assert.ok(match, 'ExecRequest 必须有 force_run 字段');
  // deny_unknown_fields + #[serde(default)]：缺字段时按 false，旧调用方不受影响。
  const exec = /pub\(crate\) struct ExecRequest \{[\s\S]*?\n\}/.exec(DTO);
  assert.ok(exec, '应能定位 ExecRequest');
  assert.match(exec[0], /force_run: bool/, 'ExecRequest 里必须真的有该字段');
});

test('daemon 侧对直连 API 复核支持边界', () => {
  const fn = /pub\(crate\) fn force_run_unsupported_reason\([\s\S]*?\n\}/.exec(SERVER_EXEC);
  assert.ok(fn, 'daemon 必须有 force_run_unsupported_reason');
  for (const needle of ['all_frames', 'frame_id', 'ISOLATED']) {
    assert.ok(fn[0].includes(needle), `daemon 复核应覆盖 ${needle}`);
  }
  assert.match(SERVER_EXEC, /if req\.force_run \{/, 'exec_value 必须按 force_run 分支');
  assert.match(SERVER_EXEC, /force_run_unsupported\(/, 'exec_value 必须调用同一份复核');
  // monitor 依赖页面内观察器，force_run 分支里必须拒绝而不是静默丢。
  assert.match(SERVER_EXEC, /--monitor 依赖页面内观察器/, '--monitor 必须被明确拒绝');
});

test('force-run 通道复用既有 cdp 命令，不重试、不抢焦点', () => {
  const fn = /pub\(crate\) async fn exec_via_cdp_runtime_evaluate\([\s\S]*?\n\}/.exec(SERVER_EXEC);
  assert.ok(fn, '应有 exec_via_cdp_runtime_evaluate');
  assert.match(fn[0], /Runtime\.evaluate/, '必须走 Runtime.evaluate');
  assert.match(fn[0], /"awaitPromise": true/, '必须支持顶层 await');
  assert.match(fn[0], /"returnByValue": true/, '必须按值回传');
  // 保留页面 CSP：不允许借 --force-run 放开 unsafe-eval。
  assert.match(
    fn[0],
    /"allowUnsafeEvalBlockedByCSP": false/,
    '必须显式保持 CSP 约束（allowUnsafeEvalBlockedByCSP:false）',
  );
  assert.match(fn[0], /cdp_evaluate_missing_payload\(/, '残缺回包必须被识别，不能报 undefined 成功');
  assert.match(fn[0], /cdp_call\(/, '必须复用 cdp_call（共享 ATB_NO_DEBUGGER 与超时语义）');
  // 单次求值：循环重试会把「脚本已执行」变成副作用翻倍。
  assert.doesNotMatch(fn[0], /loop\s*\{|while\s/, '不允许在 force-run 通道里重试');
  assert.doesNotMatch(fn[0], /bringToFront|discardSocket/, '不允许借 force-run 抢前台');
  // 结果形状与页面通道一致，并带 via 标记通道。
  assert.match(fn[0], /result\["session_key"\]/, '必须保留 session_key');
  assert.match(fn[0], /result\["tab_id"\]/, '必须保留 tab_id');
  assert.match(SERVER_EXEC, /"via": "cdp-runtime-evaluate"/, '必须标注 via');
  assert.match(fn[0], /result\.get\("threw"\)/, '运行期异常必须上浮（不能报成成功）');
});

test('exec schema 条目声明 --force-run 与 unsupported_flag', () => {
  assert.match(SCHEMA, /"--force-run": flag\(\)/, 'schema 必须列出 --force-run');
  const entry = /"exec",[\s\S]*?&\[[\s\S]*?\],\n    \);/.exec(SCHEMA);
  assert.ok(entry, '应能定位 exec 的 schema 条目');
  assert.match(entry[0], /"unsupported_flag"/, 'daemon 侧复核失败会回 unsupported_flag');
});
