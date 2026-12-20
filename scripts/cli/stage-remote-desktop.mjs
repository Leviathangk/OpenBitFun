// Stages and verifies the CLI's standalone `openbitfun-rustdesk` sidecar unit
// (`resources/openbitfun-rustdesk/`), which CLI self-updates replace atomically.
import { spawnSync } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, lstatSync, mkdirSync, readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { RUSTDESK_NOTICES, rustdeskBinaryName, verifyMediaPackage } from '../remote-desktop-package.mjs';

const [source, output, verification, release] = process.argv.slice(2);
const windows = process.platform === 'win32';
const binary = rustdeskBinaryName(windows);

if (!source || !output) {
  throw new Error('Expected a source directory (or --verify) and a staging directory');
}

if (source === '--verify') {
  verifyMediaPackage(output, { cli: true, windows, requireRustdesk: true });
  if (verification === '--source') {
    for (const file of [binary, ...RUSTDESK_NOTICES]) {
      if (!readFileSync(join(release, file)).equals(readFileSync(join(output, file)))) {
        throw new Error('Installed Remote Desktop file differs from its source: ' + file);
      }
    }
  }
  if (verification === '--probe') {
    const result = spawnSync(join(output, binary), ['--probe'], {
      encoding: 'utf8',
      timeout: 15_000,
      windowsHide: true,
    });
    if (result.status !== 0) {
      throw new Error(`Packaged openbitfun-rustdesk could not start: ${result.error?.message ?? result.stderr}`);
    }
    const info = JSON.parse(result.stdout);
    if (
      !Number.isInteger(info.protocol) ||
      info.engine !== 'rustdesk' ||
      !['screen', 'input', 'portal', 'hevc'].every(k => typeof info[k] === 'boolean')
    ) {
      throw new Error('Invalid packaged openbitfun-rustdesk probe response');
    }
  }
  process.exit(0);
}

// Resolve source directory: either `<source>` directly contains `openbitfun-rustdesk`,
// or `<source>/rustdesk` does (e.g. `~/.openbitfun/remote-desktop`).
const resolvedSource = existsSync(join(source, binary))
  ? source
  : existsSync(join(source, 'rustdesk', binary))
    ? join(source, 'rustdesk')
    : source;

mkdirSync(output, { recursive: true });
copyFileSync(join(resolvedSource, binary), join(output, binary));
if (!windows) chmodSync(join(output, binary), 0o755);
for (const notice of RUSTDESK_NOTICES) {
  copyFileSync(join(resolvedSource, notice), join(output, notice));
}
if (!windows) {
  const libSrc = join(resolvedSource, 'lib');
  if (lstatSync(libSrc, { throwIfNoEntry: false })?.isDirectory()) {
    const libDst = join(output, 'lib');
    mkdirSync(libDst, { recursive: true });
    for (const entry of readdirSync(libSrc)) {
      if (!entry.includes('.so')) continue;
      const srcPath = join(libSrc, entry);
      if (lstatSync(srcPath, { throwIfNoEntry: false })?.isFile()) {
        copyFileSync(srcPath, join(libDst, entry));
      }
    }
  }
}
verifyMediaPackage(output, { cli: true, windows, requireRustdesk: true });
