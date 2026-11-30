#!/usr/bin/env node
// 兼容入口：平台子包版本对齐已合并进 scripts/sync-version.mjs（PKG-11）。
//
// 为什么合并：`npm version` 钩子以前先跑 sync-optional-deps（写 package.json 与
// package-lock.json），再跑 sync-version（写 Cargo.toml / 文档 / Cargo.lock）。两个脚本
// 各自写文件、各自失败，第一步写成功第二步失败时没有任何一方能回滚对方 —— 工作区就停在
// 「lock 已改、版本没升」的半成品上。现在写入只由 sync-version 一个脚本持有
// backups/rollback，本文件只是保住旧命令名（脚本、CI、文档里可能还有引用）。
//
// 用法：node scripts/sync-optional-deps.mjs   # 等价于 node scripts/sync-version.mjs --deps
import { spawnSync } from 'node:child_process';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const result = spawnSync(process.execPath, [join(root, 'scripts', 'sync-version.mjs'), '--deps'], {
  cwd: process.cwd(),
  stdio: 'inherit',
});
process.exit(result.status ?? 1);
