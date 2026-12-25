import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { runInNewContext } from 'node:vm';

import { findMatchingNsh, NSH_VERSION } from './ci/install-nsh.mjs';
import {
  applyPatch,
  installedWebSource,
  isInstalledComponentCurrent,
  webRuntimeEnv,
} from './nsh-motion-runtime.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const PATCH_DIR = `patches/nsh-${NSH_VERSION.slice(1)}`;

const SAMPLE_PATCH = [
  '--- a/sample.rs',
  '+++ b/sample.rs',
  '@@ -1,3 +1,4 @@',
  ' fn main() {',
  '-    println!("old");',
  '+    println!("new");',
  '+    println!("extra");',
  ' }',
  '',
].join('\n');

test('applyPatch normalizes CRLF patch files when patching LF sources', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'openbitfun-nsh-patch-'));
  try {
    const stage = path.join(dir, 'stage');
    const target = path.join(stage, 'sample.rs');
    mkdirSync(stage, { recursive: true });
    writeFileSync(target, 'fn main() {\n    println!("old");\n}\n');

    const crlfPatch = path.join(dir, 'change.patch');
    writeFileSync(crlfPatch, SAMPLE_PATCH.replace(/\n/g, '\r\n'));

    applyPatch(stage, crlfPatch);

    const patched = readFileSync(target, 'utf8');
    assert.equal(patched, 'fn main() {\n    println!("new");\n    println!("extra");\n}\n');
    assert.equal(patched.includes('\r'), false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('applyPatch reports the failing patch path on mismatch', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'openbitfun-nsh-patch-fail-'));
  try {
    const stage = path.join(dir, 'stage');
    mkdirSync(stage, { recursive: true });
    writeFileSync(path.join(stage, 'sample.rs'), 'fn other() {}\n');

    const patch = path.join(dir, 'mismatch.patch');
    writeFileSync(patch, SAMPLE_PATCH);

    assert.throws(() => applyPatch(stage, patch), (error) => {
      assert.match(String(error?.message), /mismatch\.patch/);
      return true;
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('isInstalledComponentCurrent detects missing, stale, corrupt, and matching NSH components', (t) => {
  const dir = mkdtempSync(path.join(tmpdir(), 'openbitfun-nsh-component-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const runtimeDir = path.join(dir, 'runtime');
  const componentsDir = path.join(dir, 'components');
  mkdirSync(runtimeDir, { recursive: true });

  assert.equal(isInstalledComponentCurrent(runtimeDir, 'web', '0.10.0'), false);

  // Present runtime without components/<name>.json (source build or custom NSH_RUNTIME).
  mkdirSync(path.join(runtimeDir, 'web'), { recursive: true });
  assert.equal(isInstalledComponentCurrent(runtimeDir, 'web', '0.10.0'), true);

  // Matching release record.
  mkdirSync(componentsDir, { recursive: true });
  writeFileSync(path.join(componentsDir, 'web.json'), JSON.stringify({ version: '0.10.0', commit: 'abc' }));
  assert.equal(isInstalledComponentCurrent(runtimeDir, 'web', '0.10.0'), true);

  // Stale release record from previous NSH version.
  writeFileSync(path.join(componentsDir, 'web.json'), JSON.stringify({ version: '0.9.0', commit: 'old' }));
  assert.equal(isInstalledComponentCurrent(runtimeDir, 'web', '0.10.0'), false);

  // Corrupt record.
  writeFileSync(path.join(componentsDir, 'web.json'), '{invalid');
  assert.equal(isInstalledComponentCurrent(runtimeDir, 'web', '0.10.0'), false);
});

test('a partial or outdated web component is not reused, and explicit NSH_RUNTIME never falls back', t => {
  const dir = mkdtempSync(path.join(tmpdir(), 'openbitfun-web-source-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const runtime = path.join(dir, 'runtime');
  const web = path.join(runtime, 'web');
  mkdirSync(path.join(web, 'browser'), { recursive: true });
  for (const file of ['nsh.js', 'browser/standard.js', 'browser/bootstrap.js', 'nsh-browser.wasm']) {
    writeFileSync(path.join(web, file), 'fixture');
  }
  assert.equal(installedWebSource(runtime, false), web);
  assert.equal(installedWebSource(runtime, true), null);
  assert.throws(() => installedWebSource(runtime, true, true), /NSH_RUNTIME.*nsh-dev.wasm/);
  writeFileSync(path.join(web, 'nsh-dev.wasm'), 'fixture');
  assert.equal(installedWebSource(runtime, true), web);
  mkdirSync(path.join(dir, 'components'));
  writeFileSync(path.join(dir, 'components/web.json'), '{"version":"0.9.0"}');
  assert.equal(installedWebSource(runtime, false), null);
  assert.equal(installedWebSource(runtime, false, true), web);
});

test('.gitattributes pins patch files and patches/ assets to LF', () => {
  const checked = [
    `${PATCH_DIR}/web.patch`,
    `${PATCH_DIR}/macos.patch`,
    `${PATCH_DIR}/windows.patch`,
    `${PATCH_DIR}/linux.patch`,
    `${PATCH_DIR}/harmonyos.patch`,
    'patches/@xterm__xterm@6.1.0-beta.141.patch',
  ];
  const output = execFileSync('git', ['check-attr', 'text', 'eol', '--', ...checked], {
    cwd: ROOT,
    encoding: 'utf8',
    windowsHide: true,
  });
  for (const file of checked) {
    assert.match(output, new RegExp(`${file.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}: text: set`));
    assert.match(output, new RegExp(`${file.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}: eol: lf`));
  }
});

function hasWebRuntime(development = false) {
  const nsh = findMatchingNsh();
  const wasm = development ? 'nsh-dev.wasm' : 'nsh-browser.wasm';
  const runtime = nsh && (process.env.NSH_RUNTIME || path.resolve(path.dirname(realpathSync(nsh.binary)), '../runtime'));
  return Boolean(runtime && existsSync(path.join(runtime, 'web', 'browser', 'bootstrap.js')) && existsSync(path.join(runtime, 'web', wasm)));
}

test('packaged NSH can generate turn ids on both HTTP LAN and secure origins', t => {
  if (!hasWebRuntime(false)) {
    return t.skip('NSH web component is not installed');
  }
  const staged = webRuntimeEnv(process.env).NSH_RUNTIME;
  const bootstrap = readFileSync(path.join(staged, 'web', 'browser', 'bootstrap.js'), 'utf8');
  for (const secure of [false, true]) {
    const crypto = { getRandomValues: globalThis.crypto.getRandomValues.bind(globalThis.crypto) };
    if (secure) crypto.randomUUID = function () { assert.equal(this, crypto); return 'native'; };
    let modules;
    runInNewContext(bootstrap, {
      crypto, atob, btoa, Blob, File, URL, URLSearchParams, TextEncoder, TextDecoder, performance,
      setTimeout, clearTimeout, setInterval, clearInterval, queueMicrotask,
      __nsh_browser_bootstrap: host => { modules = host.createStandard(); },
    });
    const generator = modules.get('crypto').randomUUID;
    if (secure) {
      assert.equal(generator(), 'native');
    } else {
      // As in realm.js, expose the shim on the same Crypto instance.
      crypto.randomUUID = generator;
      const first = crypto.randomUUID();
      assert.match(first, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
      assert.notEqual(crypto.randomUUID(), first);
    }
  }
});

test('NSH web keeps native field values separate from ordinary text runs', async t => {
  if (!hasWebRuntime(false) || !hasWebRuntime(true)) {
    return t.skip('NSH web component is not installed');
  }
  const { JSDOM } = await import('jsdom');
  const { window } = new JSDOM();
  t.after(() => window.close());
  const { document, navigator } = window;
  for (const development of [true, false]) {
    const staged = webRuntimeEnv(process.env, development).NSH_RUNTIME;
    const source = readFileSync(path.join(staged, 'web', 'nsh.js'), 'utf8');
    // Exercise the staged mount operations without a WebAssembly engine or a graphics context.
    const prototype = runInNewContext(source.replace(/^export /gm, '').replaceAll('import.meta.url', '""') +
      '\nPlayer.prototype', { document, navigator, window, TextEncoder, TextDecoder });
    // NSH 0.11 queues text runs only for text blocks, even after a resize (longbridge/nsh#5973).
    const player = Object.assign(Object.create(prototype), {
      views: new Map(), styleClass: () => '', placeRun() {}, contentChanged() {}, wireInput() {},
      fieldStop() {}, inputScrolled() {}, linkStops() {}, linkRing() {},
    });
    player.op_c(['c', 1, 'text']);
    player.op_c(['c', 2, 'input']);
    const el = player.view(2);
    el._props = { label: 'Field' };
    player.op_t(['t', 1, 0, 0, 0, 0, [[0, 0, 'Caption', 0, 0]], []]);
    for (const config of [{}, { multiline: true }, { secure: true }]) {
      player.op_in(['in', 2, { ...config, placeholder: 'Example', editable: true }]);
      const field = el.querySelector(config.multiline ? 'textarea' : 'input');
      assert.equal(field.placeholder, 'Example');
      assert.equal(el.querySelectorAll('.nsh-field').length, 1);
      if (config.secure) assert.equal(field.type, 'password');
      const text = config.multiline ? 'Line 1\n\u4e2d\u6587' : 'Sample \u4e2d\u6587';
      player.op_iv(['iv', 2, text, 0]);
      assert.equal(field.value, text);
      assert.equal(field.getAttribute('aria-label'), 'Field');
      assert.equal(el.textContent, '');
      assert.equal(el.querySelector('.nsh-run'), null);
      assert.equal(player.view(1).querySelector('.nsh-run').textContent, 'Caption');
    }
  }
});

test('NSH web omits zero rotations from flat transforms', async t => {
  if (!hasWebRuntime(false)) return t.skip('NSH web component is not installed');
  const { JSDOM } = await import('jsdom');
  const { window } = new JSDOM();
  t.after(() => window.close());
  const { document, navigator } = window;
  const staged = webRuntimeEnv(process.env, false).NSH_RUNTIME;
  const source = readFileSync(path.join(staged, 'web', 'nsh.js'), 'utf8');
  const prototype = runInNewContext(source.replace(/^export /gm, '').replaceAll('import.meta.url', '""') +
    '\nPlayer.prototype', { document, navigator, window, TextEncoder, TextDecoder });

  const view = document.createElement('div');
  document.body.append(view);
  view._animation = {};
  const player = Object.assign(Object.create(prototype), {
    view: () => view,
  });
  player.op_a(['a', 1, 'transform', 'translateX(4px) rotate(0deg) rotateX(0deg) rotateY(0deg) scaleX(1) ']);
  assert.equal(view.style.transform, 'translateX(4px) rotate(0deg) scaleX(1)');
  player.op_a(['a', 1, 'transform', 'rotateX(30deg) rotateY(0deg)']);
  assert.match(view.style.transform, /rotateX\(30deg\)/);

  let played;
  view.animate = frames => { played = frames; return { cancel() {} }; };
  player.op_w(['w', 1, 0, 100, [{ transform: 'rotateX(0deg) scale(1)' }, { transform: 'rotateX(0deg) scale(2)' }]]);
  assert.deepEqual(Array.from(played, frame => frame.transform), ['scale(1)', 'scale(2)']);
  player.op_w(['w', 1, 0, 100, [{ transform: 'rotateX(0deg)' }, { transform: 'rotateX(90deg)' }]]);
  assert.deepEqual(Array.from(played, frame => frame.transform), ['rotateX(0deg)', 'rotateX(90deg)']);
});

test('NSH web snapshots only idle pixel-aligned icons and redraws them on zoom', async t => {
  if (!hasWebRuntime(false)) return t.skip('NSH web component is not installed');
  const { JSDOM } = await import('jsdom');
  const { window } = new JSDOM();
  t.after(() => window.close());
  const { document, navigator } = window;
  const staged = webRuntimeEnv(process.env, false).NSH_RUNTIME;
  const source = readFileSync(path.join(staged, 'web', 'nsh.js'), 'utf8');

  t.mock.timers.enable({ apis: ['setTimeout'] });
  let now = 0;
  const frames = [];
  const reads = [];
  class FileReader {
    readAsDataURL(blob) {
      assert.equal(blob.type, 'image/png');
      this.result = 'data:image/png;base64,AAAA';
      reads.push(this);
    }
  }
  const prototype = runInNewContext(source.replace(/^export /gm, '').replaceAll('import.meta.url', '""') +
    '\nPlayer.prototype', {
    document, navigator, window, TextEncoder, TextDecoder, devicePixelRatio: 1.5,
    FileReader, setTimeout, clearTimeout, performance: { now: () => now },
    requestAnimationFrame: fn => frames.push(fn),
  });
  const player = Object.assign(Object.create(prototype), { root: document.body, replayCanvas() {} });
  const layer = document.createElement('div');
  const scroll = Object.assign(document.createElement('div'), {
    _layer: layer, _zoom: 1, _behavior: { minZoom: 1, maxZoom: 3 },
  });
  document.body.append(scroll);
  scroll.append(layer);
  let encodes = 0;
  const icon = (size, slots = []) => {
    const el = document.createElement('div');
    const canvas = document.createElement('canvas');
    canvas.getContext = () => ({ setTransform() {}, clearRect() {} });
    canvas.toBlob = done => { encodes++; done(new window.Blob([], { type: 'image/png' })); };
    el.append(canvas);
    layer.append(el);
    return Object.assign(el, {
      _id: layer.childElementCount, _canvas: canvas, _frame: [0, 0, size, size],
      _ops: [['fillRect', 0, 0, 8, 8]], _slots: slots,
    });
  };
  window.HTMLImageElement.prototype.decode = async () => {};
  const advance = async ms => {
    now += ms;
    t.mock.timers.tick(ms);
    for (const fn of frames.splice(0)) fn(now);
    await new Promise(setImmediate);
  };

  const still = icon(14);
  for (let i = 0; i < 4; i++) {
    player.draw(still);
    await advance(250);
  }
  assert.equal(encodes, 0, 'a drawing changing every 250 ms stays live');
  await advance(250);
  assert.equal(still.firstChild, still._canvas);
  player.draw(still);
  reads[0].onload();
  await advance(500);
  assert.equal(still.firstChild, still._canvas, 'a stale FileReader cannot overwrite a redraw');
  reads[1].onload();
  await advance(0);
  assert.equal(still.firstChild.tagName, 'IMG');
  assert.equal(still._canvas.width, 0);

  scroll._zoom = 2;
  player.zoomEnded(scroll, 0, 0);
  await advance(16);
  assert.equal(still.firstChild, still._canvas);
  assert.equal(still.childElementCount, 1);
  assert.equal(still._canvas.width, 42);
  still.remove();
  scroll._zoom = 1;
  for (const el of [icon(14, [0.5]), icon(14.3), icon(15), icon(64)]) player.draw(el);
  await advance(500);
  assert.equal(encodes, 2, 'detached, animated, fractional and large drawings stay live');
});
