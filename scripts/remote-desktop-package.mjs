// Verifies staged Remote Desktop sidecar packages (`openbitfun-rustdesk` + AGPL-3.0 notices
// for CLI and Desktop, plus `openbitfun-rd-service` for Desktop local auto-unlock).
import { lstatSync } from 'node:fs';
import { join } from 'node:path';

export const RUSTDESK_NOTICES = ['LICENCE', 'NOTICES.txt'];

export function rustdeskBinaryName(windows = process.platform === 'win32') {
  return windows ? 'openbitfun-rustdesk.exe' : 'openbitfun-rustdesk';
}

export function rustdeskPackageFiles(windows = process.platform === 'win32') {
  return [rustdeskBinaryName(windows), ...RUSTDESK_NOTICES];
}

function requireFile(filePath, executable = false) {
  const stat = lstatSync(filePath, { throwIfNoEntry: false });
  if (!stat?.isFile() || !stat.size || (executable && !(stat.mode & 0o111))) {
    throw new Error(`Missing or invalid Remote Desktop package file: ${filePath}`);
  }
}

export function verifyMediaPackage(bin, {
  resources = bin,
  cli = false,
  windows = process.platform === 'win32',
  requireRustdesk = cli,
} = {}) {
  const suffix = windows ? '.exe' : '';
  const executable = !windows && process.platform !== 'win32';
  if (!cli) {
    requireFile(join(bin, 'openbitfun-rd-service' + suffix), executable);
  }
  const rustdeskDir = cli ? bin : join(resources, 'remote-desktop', 'rustdesk');
  const hasRustdeskDir = lstatSync(rustdeskDir, { throwIfNoEntry: false })?.isDirectory();
  if (requireRustdesk || hasRustdeskDir) {
    requireFile(join(rustdeskDir, rustdeskBinaryName(windows)), executable);
    for (const notice of RUSTDESK_NOTICES) {
      requireFile(join(rustdeskDir, notice));
    }
  }
}
