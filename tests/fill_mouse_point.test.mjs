// 本轮（2026-12-01）动作域修复的页面脚本契约：
//   * `readValue` 只读回读取值（`fill --verify-timeout` 的二次校验入口），
//     口令类字段不回传明文；
//   * `setValue` 的 `clear` + `value` 组合语义保持「先清空再填写」，
//     且写后 `applied` 与读回值一致的结论不变（fill 默认校验依赖它）。
//
// 断言口径与 v10close_pages 一致：把真实文件放进 vm 执行，所有产出走一次
// JSON 往返（扩展通道会序列化，String 包装对象在这一步会塌掉）。
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const HERE = dirname(fileURLToPath(import.meta.url));
const ASSETS = join(HERE, '..', 'assets');
const source = (name) => readFileSync(join(ASSETS, name), 'utf8');

function baseSandbox() {
  const sandbox = {
    console: { log() {}, warn() {}, error() {} },
    setTimeout() { return 0; },
    clearTimeout() {},
    setInterval: () => 0,
    clearInterval() {},
    queueMicrotask: (fn) => fn()
  };
  sandbox.window = sandbox;
  return sandbox;
}

/// 与 v10close_pages 的 actionSandbox 同构，但多给一个 `type` 可调的输入框，
/// 用来覆盖 password / autocomplete 的敏感字段口径。
function actionSandbox({ value = '', type = 'text', autocomplete = null } = {}) {
  const sandbox = baseSandbox();

  class FakeInput {
    constructor() {
      this.nodeType = 1;
      this.tagName = 'INPUT';
      this.type = type;
      this.id = 'q';
      this.className = '';
      this.readOnly = false;
      this.disabled = false;
      this.dataset = {};
      this._value = value;
      this._autocomplete = autocomplete;
    }
    get value() { return this._value; }
    set value(next) { this._value = String(next); }
    getAttribute(name) { return name === 'autocomplete' ? this._autocomplete : null; }
    hasAttribute() { return false; }
    setAttribute() {}
    getBoundingClientRect() { return { x: 0, y: 0, width: 200, height: 24 }; }
    scrollIntoView() {}
    contains() { return false; }
    dispatchEvent() { return true; }
    focus() {}
    click() {}
  }
  Object.defineProperty(FakeInput.prototype, 'value', {
    configurable: true,
    get() { return this._value; },
    set(next) { this._value = String(next); }
  });

  const input = new FakeInput();
  sandbox.HTMLInputElement = FakeInput;
  sandbox.HTMLTextAreaElement = class HTMLTextAreaElement {};
  sandbox.HTMLSelectElement = class HTMLSelectElement {};
  sandbox.Event = class Event {
    constructor(type, init) {
      this.type = type;
      Object.assign(this, init || {});
    }
  };
  sandbox.PointerEvent = undefined;
  sandbox.MouseEvent = undefined;
  sandbox.getComputedStyle = () => ({ visibility: 'visible', display: 'block', opacity: '1' });
  sandbox.location = { href: 'https://example.test/form' };
  sandbox.document = {
    nodeType: 9,
    title: 'Form',
    readyState: 'complete',
    scripts: [],
    documentElement: {},
    body: { querySelectorAll: () => [input] },
    querySelectorAll: (selector) => (selector === 'input#q' ? [input] : []),
    querySelector: () => null,
    elementFromPoint: () => input,
    activeElement: null
  };
  return { sandbox, input };
}

const wire = (value) => (value === undefined ? value : JSON.parse(JSON.stringify(value)));

test('readValue 只读：不写入、回传当前值与长度', () => {
  const { sandbox, input } = actionSandbox({ value: 'abc' });
  const context = vm.createContext(sandbox);
  vm.runInContext(source('page_action.js'), context, { filename: 'page_action.js' });

  const raw = wire(sandbox.__abcAct('readValue', 'input#q', {}));
  assert.equal(raw.ok, true);
  assert.equal(raw.value, 'abc');
  assert.equal(raw.length, 3);
  assert.equal(raw.empty, false);
  assert.equal(input.value, 'abc', 'readValue 不能改动输入框的值');
});

test('readValue 对空输入框回 empty:true', () => {
  const { sandbox } = actionSandbox({ value: '' });
  const context = vm.createContext(sandbox);
  vm.runInContext(source('page_action.js'), context, { filename: 'page_action.js' });

  const raw = wire(sandbox.__abcAct('readValue', 'input#q', {}));
  assert.equal(raw.ok, true);
  assert.equal(raw.value, '');
  assert.equal(raw.length, 0);
  assert.equal(raw.empty, true);
});

test('readValue 对口令字段只回掩码与长度，不回明文', () => {
  const { sandbox } = actionSandbox({ value: 'hunter2', type: 'password' });
  const context = vm.createContext(sandbox);
  vm.runInContext(source('page_action.js'), context, { filename: 'page_action.js' });

  const raw = wire(sandbox.__abcAct('readValue', 'input#q', {}));
  assert.equal(raw.ok, true);
  assert.equal(raw.value, '•••');
  assert.equal(raw.length, 7);
  assert.ok(!JSON.stringify(raw).includes('hunter2'), '回包里不能出现口令明文');
});

test('setValue 的 clear + value 组合是「先清空再填写」（P1-5）', () => {
  const { sandbox, input } = actionSandbox({ value: 'old-value' });
  const context = vm.createContext(sandbox);
  vm.runInContext(source('page_action.js'), context, { filename: 'page_action.js' });

  const raw = wire(sandbox.__abcAct('setValue', 'input#q', { value: 'new', clear: true }));
  assert.equal(raw.ok, true);
  assert.equal(raw.applied, true);
  assert.equal(input.value, 'new', '必须是被新值整体替换，而不是拼在原值后面');
  assert.equal(raw.value, 'new');
  assert.equal(raw.expected, 'new');
});

test('setValue 只清空（value 为空串）也回 applied:true', () => {
  const { sandbox, input } = actionSandbox({ value: 'old-value' });
  const context = vm.createContext(sandbox);
  vm.runInContext(source('page_action.js'), context, { filename: 'page_action.js' });

  const raw = wire(sandbox.__abcAct('setValue', 'input#q', { value: '', clear: true }));
  assert.equal(raw.ok, true);
  assert.equal(raw.applied, true);
  assert.equal(input.value, '');
});
