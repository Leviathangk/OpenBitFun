// Verifies staged Remote Desktop sidecar packages (`openbitfun-rustdesk` + AGPL-3.0 notices
// for CLI and Desktop, plus `openbitfun-rd-service`: next to the Desktop executable on every
// platform, and inside the CLI unit on Windows, where only the service can host a desktop).
import { lstatSync } from 'node:fs';
import { join } from 'node:path';

export const RUSTDESK_NOTICES = ['LICENCE', 'NOTICES.txt'];

export function rustdeskBinaryName(windows = process.platform === 'win32') {
  return windows ? 'openbitfun-rustdesk.exe' : 'openbitfun-rustdesk';
}

export const WINDOWS_SERVICE = 'openbitfun-rd-service.exe';

// The CLI unit. Keep in sync with `stream_package_files` in the Rust crate.
export function rustdeskPackageFiles(windows = process.platform === 'win32') {
  return [rustdeskBinaryName(windows), ...RUSTDESK_NOTICES, ...(windows ? [WINDOWS_SERVICE] : [])];
}

function requireFile(filePath, executable = false) {
  const stat = lstatSync(filePath, { throwIfNoEntry: false });
  if (!stat?.isFile() || !stat.size || (executable && !(stat.mode & 0o111))) {
    throw new Error(`Missing or invalid Remote Desktop package file: ${filePath}`);
  }
}

export function verifyMediaPackage(bin, {
  resources = bin,
  helpers = null,
  cli = false,
  windows = process.platform === 'win32',
  requireRustdesk = cli,
} = {}) {
  const suffix = windows ? '.exe' : '';
  const executable = !windows && process.platform !== 'win32';
  if (!cli || windows) {
    requireFile(join(bin, 'openbitfun-rd-service' + suffix), executable);
  }
  const rustdeskDir = cli ? bin : join(resources, 'remote-desktop', 'rustdesk');
  const hasRustdeskDir = lstatSync(rustdeskDir, { throwIfNoEntry: false })?.isDirectory();
  const hasHelpersBinary = helpers
    ? Boolean(lstatSync(join(helpers, rustdeskBinaryName(windows)), { throwIfNoEntry: false }))
    : false;
  if (requireRustdesk || hasRustdeskDir || hasHelpersBinary) {
    const binaryDir = helpers ?? rustdeskDir;
    requireFile(join(binaryDir, rustdeskBinaryName(windows)), executable);
    for (const notice of RUSTDESK_NOTICES) {
      requireFile(join(rustdeskDir, notice));
    }
    if (helpers) {
      // On macOS, Mach-O binaries and nested `.app` bundles must stay under `Contents/Helpers/`,
      // never inside `Contents/Resources/remote-desktop/rustdesk/`.
      for (const forbidden of [rustdeskBinaryName(windows), 'client']) {
        if (lstatSync(join(rustdeskDir, forbidden), { throwIfNoEntry: false })) {
          throw new Error(
            `Unexpected macOS code entry under Resources (belongs in Contents/Helpers): ${join(rustdeskDir, forbidden)}`,
          );
        }
      }
      for (const [bundle, exe] of [
        ['openbitfun-rd.app', 'openbitfun-rd'],
        ['RustDesk.app', 'RustDesk'],
      ]) {
        const helperApp = join(helpers, bundle);
        if (lstatSync(helperApp, { throwIfNoEntry: false })?.isDirectory()) {
          requireFile(join(helperApp, 'Contents', 'MacOS', exe), executable);
        }
      }
    }
  }
}
