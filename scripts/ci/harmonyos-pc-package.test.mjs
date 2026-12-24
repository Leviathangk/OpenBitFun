import assert from 'node:assert/strict';
import test from 'node:test';
import { harmonyVersionCode, verifyPcPackage } from './harmonyos-pc-package.mjs';

test('HarmonyOS version codes order beta, stable and the next patch without collisions', () => {
  const versions = ['2.0.0-beta.1', '2.0.0-beta.2', '2.0.0', '2.0.1-beta.1', '2.1.0', '3.0.0'];
  let last = 2000000; // Previously distributed developer build.
  for (const version of versions) {
    const code = harmonyVersionCode(version);
    assert.ok(code > last);
    last = code;
  }
  for (const version of ['2.0.0-beta.999', '2.100.0', '2.0.1000', '22.0.0', '2.0.0-rc.1']) {
    assert.throws(() => harmonyVersionCode(version));
  }
});

test('unsigned and signing jobs require the same PC-only arm64 package', () => {
  const files = ['libs/arm64-v8a/libopenbitfun_desktop_lib.so', 'libs/arm64-v8a/libnsh_platform_harmonyos.so'];
  const app = { bundleName: 'com.openbitfun.desktop', version: { name: '2.0.0', code: 200000999 } };
  const entry = { distro: { moduleType: 'entry' }, deviceType: ['2in1'], apiVersion: { compatible: 20 } };
  const pack = { app, modules: [entry] };
  assert.equal(verifyPcPackage(pack, files, '2.0.0'), 20);
  assert.throws(() => verifyPcPackage(pack, files, '2.0.1'), /version/);
  assert.throws(() => verifyPcPackage(pack, files.slice(1), '2.0.0'), /Missing arm64/);
  assert.throws(() => verifyPcPackage({ ...pack, modules: [{ ...entry, deviceType: ['phone'] }] }, files, '2.0.0'), /entry module/);
});
