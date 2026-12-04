// `atb challenge grid` / `atb challenge pick` 的假扩展契约测试（CONTRACT §6）。
//
// 走完整链路：真 atb 二进制 → daemon → 假扩展 WS（tests/mock_extension.mjs）。
// mock 侧只在 `mockGrid` / `mockPick` 打开时才给 recaptcha 双帧与图像面板，
// 默认回包与已有用例逐字一致。
//
// 环境要求：
//   * 先 `cargo build`（或 ABC_CLI=target/release/atb... 指定二进制）；
//   * 18767 不能被真实 daemon 占用（否则会连到用户的浏览器上）；
//   * 面板截图默认落盘到 <ATB_HOME>/grid，测试结束随临时 HOME 一起删掉。
//
// 契约里 9 条断言按顺序编号，失败时会打印实际回包原文，便于区分「测试写错」和
// 「daemon 还没实现」。
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { startMockExtension } from './mock_extension.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO = path.resolve(HERE, '..');
const API_PORT = 18767;
const BIN = process.env.ABC_CLI
  ? path.resolve(REPO, process.env.ABC_CLI)
  : path.join(REPO, 'target', 'debug', process.platform === 'win32' ? 'atb.exe' : 'atb');

// mock 面板的默认形态：3×3、第 6 格已选、无错误条、未过期。
const DEFAULT_GRID = {
  visible: true,
  selected: [6],
  error_bar: null,
  error_kind: null,
  expired: false,
};

let home = null;
let env = null;
let mock = null;
let ready = false;
let unavailableReason = '';

function portBusy(port) {
  return new Promise((resolve) => {
    const socket = net.connect({ host: '127.0.0.1', port });
    socket.setTimeout(500);
    socket.on('connect', () => {
      socket.destroy();
      resolve(true);
    });
    socket.on('error', () => resolve(false));
    socket.on('timeout', () => {
      socket.destroy();
      resolve(false);
    });
  });
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

function parseJson(text) {
  const trimmed = String(text || '').trim();
  const at = trimmed.indexOf('{');
  if (at < 0) return null;
  try {
    return JSON.parse(trimmed.slice(at));
  } catch {
    return null;
  }
}

/// 跑一次 atb；用异步 spawn（spawnSync 会卡住事件循环，假扩展就回不了 daemon 的命令）。
function run(args, timeout = 60000) {
  return new Promise((resolve) => {
    const child = spawn(BIN, args, { env, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (chunk) => {
      stdout += chunk;
    });
    child.stderr.on('data', (chunk) => {
      stderr += chunk;
    });
    const timer = setTimeout(() => child.kill(), timeout);
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code, stdout: stdout.trim(), stderr: stderr.trim(), json: parseJson(stdout) });
    });
  });
}

/// 断言失败时把回包原文带出来：daemon 未就绪时最容易出现「字段缺失」。
function detail(res) {
  const body = res.json ? JSON.stringify(res.json) : res.stdout || res.stderr;
  return `\nexit=${res.code}\nstdout=${res.stdout || '(empty)'}\nstderr=${res.stderr || '(empty)'}\nbody=${body}`;
}

function setGrid(patch = {}) {
  if (!mock) return;
  mock.state.mockGrid = { ...DEFAULT_GRID, ...patch };
}

test.before(async () => {
  if (!fs.existsSync(BIN)) {
    unavailableReason = `缺少 atb 二进制：${BIN}（先 cargo build，或设 ABC_CLI 指向已有构建）`;
    return;
  }
  // 临时 HOME / ATB_HOME 始终准备好：dry-run 不连 daemon，但也不该读到本机真实配置。
  home = fs.mkdtempSync(path.join(os.tmpdir(), 'atb-grid-'));
  const atbHome = path.join(home, '.atb');
  fs.mkdirSync(atbHome, { recursive: true });
  const extPort = await freePort();
  fs.writeFileSync(path.join(atbHome, 'config.json'), JSON.stringify({ extension_port: extPort }));

  env = { ...process.env, HOME: home, USERPROFILE: home, ATB_HOME: atbHome };
  // 这些开关会改写退出码 / 输出格式，必须清掉，否则断言口径不可信。
  for (const key of ['ATB_EXIT0', 'AGENT_BROWSER_CLI_EXIT0', 'ATB_PRETTY', 'ATB_FORMAT']) {
    delete env[key];
  }

  if (await portBusy(API_PORT)) {
    // 18767 是写死的 API 端口：被真实 daemon 占着时，任何非 dry-run 命令都会打到
    // 用户的浏览器上。不杀进程，只把依赖 daemon 的断言标 skip（CI 干净 runner 不受影响）。
    unavailableReason = `API 端口 ${API_PORT} 已被占用（大概有真实 daemon 在跑）：先 \`atb stop\` 再跑本测试`;
    return;
  }

  mock = startMockExtension({ port: extPort, mockGrid: { ...DEFAULT_GRID } });
  // 第一条命令会把 daemon 拉起来；daemon 就绪后假扩展才连得上。
  const first = await run(['tabs']);
  const connected = await mock.waitConnected(8000);
  let tabs = first;
  for (let i = 0; i < 40 && (tabs.json?.result?.metadata?.tabs_count ?? 0) < 1; i += 1) {
    if (connected) {
      // 扩展刚连上时 daemon 需要一轮 tabs_update 才会把 tab 注册进会话。
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    tabs = await run(['tabs']);
  }
  if (tabs.json?.result?.metadata?.tabs_count < 1) {
    unavailableReason = `假扩展没有注册到标签页：${tabs.stdout || tabs.stderr}`;
    return;
  }
  ready = true;
});

test.after(async () => {
  if (ready) await run(['stop'], 20000).catch(() => {});
  try {
    mock?.close();
  } catch {
    /* ignore */
  }
  if (home) {
    try {
      fs.rmSync(home, { recursive: true, force: true });
    } catch {
      /* ignore */
    }
  }
});

function skipIfUnavailable(t) {
  if (!ready) {
    t.skip(unavailableReason || '运行环境未就绪');
    return true;
  }
  return false;
}

// 1) grid --dry-run：不连 daemon，exit 0，result.dry_run === true，would 非空。
test('1) challenge grid --dry-run 只输出计划，不连 daemon', async (t) => {
  // 这条不依赖 daemon：即使 18767 被真实 daemon 占着也应该能跑。
  if (!env) {
    t.skip(unavailableReason || '缺少 atb 二进制');
    return;
  }
  const before = mock ? mock.state.commands.length : 0;
  const res = await run(['challenge', 'grid', '--dry-run']);
  assert.equal(res.code, 0, `dry-run 应 exit 0${detail(res)}`);
  const result = res.json?.result;
  assert.equal(result?.dry_run, true, `缺少 result.dry_run === true${detail(res)}`);
  assert.ok(Array.isArray(result.would) && result.would.length > 0, `would 不能为空${detail(res)}`);
  assert.match(result.would.join('\n'), /grid|面板/, `would 应说明会读面板${detail(res)}`);
  assert.equal(result?.target?.resolved, false, `dry-run 不应解析目标标签页${detail(res)}`);
  // 真·不连 daemon：dry-run 不该给扩展下发任何命令。
  if (mock) {
    assert.equal(
      mock.state.commands.length,
      before,
      `dry-run 不应产生扩展命令，实际新增 ${mock.state.commands.slice(before).join(',')}`,
    );
  }
});

// 2) challenge grid：9 格 + 仿射换算（frame rect x 84.4 + 格中心 70 = 154.4）。
test('2) challenge grid 回 9 格，page 坐标 == frame 原点 + local 中心', async (t) => {
  if (skipIfUnavailable(t)) return;
  setGrid();
  const res = await run(['challenge', 'grid']);
  assert.equal(res.code, 0, `grid 应 exit 0${detail(res)}`);
  const result = res.json?.result;
  assert.equal(result?.ok, true, `result.ok 应为 true${detail(res)}`);
  assert.equal(result?.action, 'grid', `action 应为 grid${detail(res)}`);
  assert.equal(result?.tiles?.length, 9, `tiles 应为 9 格${detail(res)}`);
  const first = result.tiles[0];
  assert.ok(
    Math.abs(Number(first?.page?.x) - 154.4) <= 0.5,
    `tiles[0].page.x 应≈154.4（84.4+70），实际 ${first?.page?.x}${detail(res)}`,
  );
  assert.equal(first?.local?.x, 70, `tiles[0].local.x 应为 70${detail(res)}`);
  assert.equal(result?.rows, 3, `rows 应为 3${detail(res)}`);
  assert.equal(result?.cols, 3, `cols 应为 3${detail(res)}`);
  // 帧定位：frames 里只有 bframe(249) 能匹配，frame_id 必须对上；
  // 盒模型 400×580 才能把 local 70 换算成 page 154.4。
  assert.equal(result?.frame?.frame_id, 249, `frame.frame_id 应为 249${detail(res)}`);
  assert.equal(result?.frame?.rect?.w, 400, `frame.rect.w 应为 400${detail(res)}`);
});

// 3) selected 数组与 tiles[].selected 严格一致。
test('3) selected 数组与 tiles[].selected 一致', async (t) => {
  if (skipIfUnavailable(t)) return;
  setGrid({ selected: [6] });
  const res = await run(['challenge', 'grid']);
  assert.equal(res.code, 0, `grid 应 exit 0${detail(res)}`);
  const result = res.json?.result;
  assert.ok(Array.isArray(result?.selected), `selected 应为数组${detail(res)}`);
  const fromTiles = (result.tiles || [])
    .filter((tile) => tile.selected === true)
    .map((tile) => tile.index);
  assert.deepEqual(result.selected, fromTiles, `selected 与 tiles[].selected 不一致${detail(res)}`);
  assert.deepEqual(result.selected, [6], `mock 配的选中格是 6${detail(res)}`);
  assert.equal(result.tiles[5]?.selected, true, `第 6 格应为已选${detail(res)}`);
});

// 4) 截图确实落盘，且文件字节数 == 回包 shot.bytes。
test('4) shot.path 存在，实际字节数 == shot.bytes', async (t) => {
  if (skipIfUnavailable(t)) return;
  setGrid();
  const res = await run(['challenge', 'grid']);
  assert.equal(res.code, 0, `grid 应 exit 0${detail(res)}`);
  const shot = res.json?.result?.shot;
  assert.ok(shot && typeof shot.path === 'string', `shot.path 缺失（可能是 shot_failed）${detail(res)}`);
  assert.ok(fs.existsSync(shot.path), `截图文件不存在：${shot.path}${detail(res)}`);
  const actual = fs.statSync(shot.path).size;
  assert.equal(actual, shot.bytes, `落盘 ${actual} 字节，回包 ${shot.bytes} 字节${detail(res)}`);
  assert.ok(actual > 100, `截图内容过小（${actual} 字节），mock 回包可能没走带 clip 的分支${detail(res)}`);
});

// 5) 面板不可见 → exit 1 + challenge_no_panel。
test('5) 面板不可见：exit 1 + challenge_no_panel', async (t) => {
  if (skipIfUnavailable(t)) return;
  setGrid({ visible: false });
  try {
    const res = await run(['challenge', 'grid']);
    assert.equal(res.code, 1, `面板不在应 exit 1${detail(res)}`);
    assert.equal(
      res.json?.error_code,
      'challenge_no_panel',
      `error_code 应为 challenge_no_panel${detail(res)}`,
    );
  } finally {
    setGrid();
  }
});

// 6) pick --tiles 1,6：点两格、不提交、回读新面板。
test('6) challenge pick --tiles 1,6 点两格且回读面板', async (t) => {
  if (skipIfUnavailable(t)) return;
  setGrid();
  const res = await run(['challenge', 'pick', '--tiles', '1,6']);
  assert.equal(res.code, 0, `pick 应 exit 0（outcome 不是退出码）${detail(res)}`);
  const result = res.json?.result;
  assert.equal(result?.clicked?.length, 2, `clicked 应有 2 条${detail(res)}`);
  assert.equal(result?.verify_clicked, false, `未加 --verify 时不应点验证${detail(res)}`);
  assert.equal(result?.outcome, 'grid', `未 verify 时 outcome 应为 grid${detail(res)}`);
  assert.equal(result?.grid?.tiles?.length, 9, `默认 with_grid 应回读 9 格${detail(res)}`);
});

// 7) pick --verify：点完验证 + mock 配错误条 → outcome=failed。
test('7) challenge pick --verify：verify_clicked=true 且 outcome=failed', async (t) => {
  if (skipIfUnavailable(t)) return;
  setGrid({ error_bar: 'Please select all matching images.', error_kind: 'select_more' });
  // verify 之后 daemon 会用 action=status 判 passed（token_ready || !detected）。
  // mock 默认场景是 cleared（detected:false），会被误判成「已经过」→ outcome=passed，
  // 因此这里切成「仍在拦」的场景，才能走到 error_bar → failed 分支。
  const scenarioBefore = mock.state.challengeScenario;
  mock.state.challengeScenario = 'timeout';
  try {
    const res = await run(['challenge', 'pick', '--verify']);
    assert.equal(res.code, 0, `pick 应 exit 0（outcome 不是退出码）${detail(res)}`);
    const result = res.json?.result;
    assert.equal(result?.verify_clicked, true, `verify_clicked 应为 true${detail(res)}`);
    assert.equal(result?.outcome, 'failed', `有错误条时 outcome 应为 failed${detail(res)}`);
    assert.equal(
      result?.grid?.error_bar,
      'Please select all matching images.',
      `回读面板应带错误条${detail(res)}`,
    );
  } finally {
    mock.state.challengeScenario = scenarioBefore;
    setGrid();
  }
});

// 8) pick --tiles 99：越界 → exit 2 + challenge_pick_out_of_range（CONTRACT §6.8）。
test('8) challenge pick --tiles 99：exit 2 + challenge_pick_out_of_range', async (t) => {
  if (skipIfUnavailable(t)) return;
  setGrid();
  const res = await run(['challenge', 'pick', '--tiles', '99']);
  assert.equal(res.code, 2, `越界格号应 exit 2${detail(res)}`);
  assert.equal(
    res.json?.error_code,
    'challenge_pick_out_of_range',
    `error_code 应为 challenge_pick_out_of_range${detail(res)}`,
  );
});

// 9) pick --tiles '' 且无 --verify：什么都不点 → exit 2 + challenge_pick_nothing。
test('9) challenge pick --tiles "" 且无 --verify：exit 2 + challenge_pick_nothing', async (t) => {
  if (skipIfUnavailable(t)) return;
  const res = await run(['challenge', 'pick', '--tiles', '']);
  assert.equal(res.code, 2, `空 tiles 应 exit 2${detail(res)}`);
  assert.equal(
    res.json?.error_code,
    'challenge_pick_nothing',
    `error_code 应为 challenge_pick_nothing${detail(res)}`,
  );
});
