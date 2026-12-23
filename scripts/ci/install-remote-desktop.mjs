#!/usr/bin/env node
// Installs the standalone `openbitfun-rustdesk` remote desktop sidecar built from
// the OpenBitFun RustDesk fork (`AGPL-3.0-only`, separate external OS process so
// OpenBitFun itself stays MIT-clean with zero AGPL linkage).
//
// Archives are verified against pinned SHA-256 digests when downloading from
// GitHub Releases (`bobleer/rustdesk`). Developers building the fork locally can
// also stage a local binary via `OPENBITFUN_RUSTDESK_BIN`.
//
// Usage:
//   node scripts/ci/install-remote-desktop.mjs [--dir <dir>] [--target <rust-triple>] [--force]
//   node scripts/ci/install-remote-desktop.mjs --ensure [--dir <dir>] [--target <rust-triple>]
//   node scripts/ci/install-remote-desktop.mjs --postinstall [--dir <dir>]

import { execFileSync } from 'node:child_process';
import {
  chmodSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { downloadAsset } from './download-asset.mjs';
import { RUSTDESK_NOTICES, rustdeskBinaryName } from '../remote-desktop-package.mjs';

export const RUSTDESK_REPO = 'bobleer/rustdesk';
export const RUSTDESK_VERSION = 'v1.5.5-obf.15';

// Pinned 64-hex SHA-256 digests from the `bobleer/rustdesk` `openbitfun-sidecar.yml`
// release workflow (`SHA256SUMS.txt` for `v1.5.5-obf.15`).
export const RUSTDESK_ASSETS = {
  'darwin-arm64': {
    asset: 'openbitfun-rustdesk-darwin-arm64.tar.gz',
    sha256: 'd592f1774f5184317a59f8687d6cb5174f750b0959c99abc3035bb625c5120f6',
    kind: 'tar.gz',
  },
  'darwin-x64': {
    asset: 'openbitfun-rustdesk-darwin-x64.tar.gz',
    sha256: '38e9cb87cdfb4254bc0cff89aa17d158cd4bfedcd3bd835e297307c4a22af03f',
    kind: 'tar.gz',
  },
  'win32-x64': {
    asset: 'openbitfun-rustdesk-win32-x64.zip',
    sha256: 'b85940ead8965349e55929c6947de2efd6eacb552e812442f5fd07590f9c15bc',
    kind: 'zip',
  },
  'win32-arm64': {
    asset: 'openbitfun-rustdesk-win32-arm64.zip',
    sha256: '3f760789ba26a06dfbe43a9276b412b7cca51fbbd00e1c19d332a062203c0a6b',
    kind: 'zip',
  },
  'linux-x64': {
    asset: 'openbitfun-rustdesk-linux-x64.tar.gz',
    sha256: 'eaedc95d51980d816a6d56e2d127af8d67bc1eaa026c2c3e7a8c17c2899e1da5',
    kind: 'tar.gz',
  },
  'linux-arm64': {
    asset: 'openbitfun-rustdesk-linux-arm64.tar.gz',
    sha256: '87f16b58f71db7f871d21345a04c6b750fdf3bd4b60de4c50d4957bdfeee8035',
    kind: 'tar.gz',
  },
};

export function targetTripleToPlatformArch(target) {
  const normalized = String(target ?? '').trim();
  if (!normalized) return null;
  const platform = normalized.includes('apple-darwin')
    ? 'darwin'
    : normalized.includes('windows')
      ? 'win32'
      : normalized.includes('linux')
        ? 'linux'
        : null;
  const arch = normalized.startsWith('aarch64-') || normalized.startsWith('arm64-')
    ? 'arm64'
    : normalized.startsWith('x86_64-')
      ? 'x64'
      : null;
  if (!platform || !arch) {
    throw new Error(`Unsupported remote desktop target triple: ${normalized}`);
  }
  return { platform, arch };
}

export function defaultRemoteDesktopDir(env = process.env) {
  const override = String(env.OPENBITFUN_REMOTE_DESKTOP_DIR ?? '').trim();
  return override || path.join(homedir(), '.openbitfun', 'remote-desktop');
}

export function remoteDesktopTargetDir({
  target = null,
  platform = null,
  arch = null,
  env = process.env,
  hostPlatform = process.platform,
  hostArch = process.arch,
} = {}) {
  const override = String(env.OPENBITFUN_REMOTE_DESKTOP_DIR ?? '').trim();
  if (override) return override;
  const resolved = target
    ? targetTripleToPlatformArch(target)
    : { platform: platform ?? hostPlatform, arch: arch ?? hostArch };
  if (resolved.platform === hostPlatform && resolved.arch === hostArch) {
    return defaultRemoteDesktopDir(env);
  }
  return path.join(homedir(), '.openbitfun', 'remote-desktop-targets', `${resolved.platform}-${resolved.arch}`);
}

export function rustdeskAsset(platform = process.platform, arch = process.arch, overrides = {}) {
  const entry = RUSTDESK_ASSETS[`${platform}-${arch}`];
  if (!entry) {
    throw new Error(`No openbitfun-rustdesk ${RUSTDESK_VERSION} target for ${platform}-${arch}`);
  }
  const sha256 = overrides.sha256 ?? entry.sha256;
  return {
    ...entry,
    sha256,
    version: RUSTDESK_VERSION,
    url: `https://github.com/${RUSTDESK_REPO}/releases/download/${RUSTDESK_VERSION}/${entry.asset}`,
  };
}

export function rustdeskClientRelPath(platform = process.platform) {
  if (platform === 'darwin') return path.join('client', 'openbitfun-rd.app', 'Contents', 'MacOS', 'openbitfun-rd');
  if (platform === 'win32') return path.join('client', 'openbitfun-rd.exe');
  return path.join('client', 'openbitfun-rd');
}

export function rustdeskBinaryCandidates(componentDir, platform = process.platform) {
  const binName = rustdeskBinaryName(platform === 'win32');
  return [
    path.join(componentDir, binName),
    path.join(componentDir, 'package', binName),
  ];
}

export function findInstalledBinary(componentDir, candidates) {
  for (const candidate of candidates) {
    if (existsSync(candidate)) return candidate;
  }
  return null;
}

export function readInstalledVersion(componentDir) {
  const marker = path.join(componentDir, '.version');
  if (!existsSync(marker)) return null;
  try {
    return readFileSync(marker, 'utf8').trim() || null;
  } catch {
    return null;
  }
}

function moveDirectory(from, to) {
  try {
    renameSync(from, to);
  } catch (error) {
    if (!['EXDEV', 'EPERM', 'EBUSY', 'EACCES'].includes(error?.code)) throw error;
    cpSync(from, to, { recursive: true, dereference: false, verbatimSymlinks: true });
  }
}

function extractArchive(archivePath, kind, destDir, platform = process.platform) {
  if (kind === 'tar.gz') {
    execFileSync('tar', ['-xzf', archivePath, '-C', destDir], {
      stdio: 'inherit',
      windowsHide: true,
    });
    return;
  }
  if (kind === 'zip') {
    try {
      execFileSync('tar', ['-xf', archivePath, '-C', destDir], {
        stdio: 'inherit',
        windowsHide: true,
      });
      return;
    } catch (tarError) {
      if (platform !== 'win32') throw tarError;
      execFileSync(
        'powershell.exe',
        [
          '-NoProfile',
          '-NonInteractive',
          '-Command',
          `Expand-Archive -LiteralPath '${archivePath.replace(/'/g, "''")}' -DestinationPath '${destDir.replace(/'/g, "''")}' -Force`,
        ],
        { stdio: 'inherit', windowsHide: true },
      );
      return;
    }
  }
  throw new Error(`Unsupported archive kind: ${kind}`);
}

function clearMacQuarantine(targetPath, platform = process.platform) {
  if (platform !== 'darwin') return;
  try {
    execFileSync('xattr', ['-dr', 'com.apple.quarantine', targetPath], {
      stdio: 'ignore',
      windowsHide: true,
    });
  } catch {
    // Attribute is absent or xattr is unavailable; safe to ignore.
  }
}

function defaultNoticesText() {
  return [
    'OpenBitFun Remote Desktop Sidecar (openbitfun-rustdesk)',
    'License: GNU Affero General Public License v3.0 (AGPL-3.0-only)',
    `Corresponding source: https://github.com/${RUSTDESK_REPO} (branch: openbitfun)`,
    'Upstream project: https://github.com/rustdesk/rustdesk',
    '',
  ].join('\n');
}

function stageLocalRustDesk(localBin, componentDir, platform) {
  if (!existsSync(localBin)) {
    throw new Error(`OPENBITFUN_RUSTDESK_BIN does not exist: ${localBin}`);
  }
  const work = mkdtempSync(path.join(tmpdir(), 'openbitfun-rustdesk-local-'));
  try {
    const stage = path.join(work, 'stage');
    mkdirSync(stage, { recursive: true });
    const binName = rustdeskBinaryName(platform === 'win32');
    const destBin = path.join(stage, binName);
    copyFileSync(localBin, destBin);
    if (platform !== 'win32') {
      try {
        chmodSync(destBin, 0o755);
      } catch {
        // Ignore non-fatal chmod issues.
      }
    }
    const localDir = path.dirname(localBin);
    const repoRootGuess = path.resolve(localDir, '../..');
    for (const notice of RUSTDESK_NOTICES) {
      const sibling = path.join(localDir, notice);
      const repoNotice = path.join(repoRootGuess, notice);
      if (existsSync(sibling)) {
        copyFileSync(sibling, path.join(stage, notice));
      } else if (existsSync(repoNotice)) {
        copyFileSync(repoNotice, path.join(stage, notice));
      } else if (notice === 'NOTICES.txt') {
        writeFileSync(path.join(stage, notice), defaultNoticesText());
      } else {
        writeFileSync(
          path.join(stage, notice),
          `GNU AFFERO GENERAL PUBLIC LICENSE Version 3 — see https://github.com/${RUSTDESK_REPO}/blob/openbitfun/LICENCE\n`,
        );
      }
    }
    writeFileSync(path.join(stage, '.version'), `${RUSTDESK_VERSION}\n`);
    rmSync(componentDir, { recursive: true, force: true });
    mkdirSync(path.dirname(componentDir), { recursive: true });
    moveDirectory(stage, componentDir);
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
  const installedBin = findInstalledBinary(componentDir, rustdeskBinaryCandidates(componentDir, platform));
  console.log(`[install-remote-desktop] Staged local openbitfun-rustdesk from ${localBin} (${installedBin})`);
  return { binary: installedBin, version: RUSTDESK_VERSION, installed: true };
}

export async function installRustDesk({
  env = process.env,
  dir = defaultRemoteDesktopDir(env),
  platform = process.platform,
  arch = process.arch,
  force = false,
  sha256 = null,
  downloadFn,
} = {}) {
  const componentDir = path.join(dir, 'rustdesk');
  const existingBin = findInstalledBinary(componentDir, rustdeskBinaryCandidates(componentDir, platform));
  const hasNotices = RUSTDESK_NOTICES.every(n => existsSync(path.join(componentDir, n)));
  if (!force && existingBin && hasNotices && readInstalledVersion(componentDir) === RUSTDESK_VERSION) {
    console.log(`[install-remote-desktop] Using existing openbitfun-rustdesk ${RUSTDESK_VERSION} (${existingBin})`);
    return { binary: existingBin, version: RUSTDESK_VERSION, installed: false };
  }

  const localBin = String(env.OPENBITFUN_RUSTDESK_BIN ?? '').trim();
  if (localBin) {
    return stageLocalRustDesk(localBin, componentDir, platform);
  }

  const release = rustdeskAsset(platform, arch, {
    sha256: sha256 ?? (String(env.OPENBITFUN_RUSTDESK_SHA256 ?? '').trim() || null),
  });
  if (!release.sha256 || !/^[0-9a-f]{64}$/i.test(release.sha256)) {
    throw new Error(
      `No pinned SHA-256 digest configured for ${release.asset} (${RUSTDESK_VERSION}). ` +
        `Publish tag ${RUSTDESK_VERSION} on https://github.com/${RUSTDESK_REPO} and pin SHA256SUMS.txt, ` +
        'or build locally and set OPENBITFUN_RUSTDESK_BIN.',
    );
  }

  const { asset, kind } = release;
  console.log(`[install-remote-desktop] Installing openbitfun-rustdesk ${RUSTDESK_VERSION} (${asset}) into ${componentDir}`);

  const work = mkdtempSync(path.join(tmpdir(), 'openbitfun-rustdesk-'));
  try {
    const extractDir = path.join(work, 'extract');
    mkdirSync(extractDir, { recursive: true });
    const archive = await downloadAsset(release, work, { env, download: downloadFn });
    extractArchive(archive, kind, extractDir, platform);

    const nestedDir = [
      path.join(extractDir, 'openbitfun-rustdesk'),
      path.join(extractDir, 'package'),
    ].find(candidate => existsSync(candidate));
    const stage = nestedDir ?? extractDir;
    const stagedBin = findInstalledBinary(stage, rustdeskBinaryCandidates(stage, platform));
    if (!stagedBin) {
      throw new Error(`${asset} did not contain openbitfun-rustdesk binary`);
    }
    for (const notice of RUSTDESK_NOTICES) {
      if (!existsSync(path.join(stage, notice))) {
        throw new Error(`${asset} did not contain required AGPL-3.0 notice: ${notice}`);
      }
    }
    if (platform !== 'win32') {
      try {
        chmodSync(stagedBin, 0o755);
      } catch {
        // Ignore non-fatal chmod issues.
      }
      const stagedClient = path.join(stage, rustdeskClientRelPath(platform));
      if (existsSync(stagedClient)) {
        try {
          chmodSync(stagedClient, 0o755);
        } catch {
          // Ignore non-fatal chmod issues.
        }
      }
    }
    writeFileSync(path.join(stage, '.version'), `${RUSTDESK_VERSION}\n`);

    rmSync(componentDir, { recursive: true, force: true });
    mkdirSync(path.dirname(componentDir), { recursive: true });
    moveDirectory(stage, componentDir);
  } finally {
    rmSync(work, { recursive: true, force: true });
  }

  clearMacQuarantine(componentDir, platform);
  const installedBin = findInstalledBinary(componentDir, rustdeskBinaryCandidates(componentDir, platform));
  console.log(`[install-remote-desktop] Installed openbitfun-rustdesk ${RUSTDESK_VERSION} (${installedBin})`);
  return { binary: installedBin, version: RUSTDESK_VERSION, installed: true };
}

export async function ensureRemoteDesktop({
  dir,
  target = null,
  env = process.env,
  platform = process.platform,
  arch = process.arch,
  postinstall = false,
  force = false,
  installRustDeskFn = installRustDesk,
} = {}) {
  const resolvedTarget = target ? targetTripleToPlatformArch(target) : null;
  const effectivePlatform = resolvedTarget?.platform ?? platform;
  const effectiveArch = resolvedTarget?.arch ?? arch;
  const installDir = dir ?? remoteDesktopTargetDir({
    platform: effectivePlatform,
    arch: effectiveArch,
    env,
  });
  if (env.OPENBITFUN_SKIP_REMOTE_DESKTOP_INSTALL === '1') {
    console.log(
      '[install-remote-desktop] Skipping remote desktop sidecar (OPENBITFUN_SKIP_REMOTE_DESKTOP_INSTALL=1).',
    );
    return { skipped: true, reason: 'env' };
  }
  if (postinstall && env.CI) {
    console.log(
      '[install-remote-desktop] Skipping remote desktop download in CI postinstall (run "pnpm run remote-desktop:install" when needed).',
    );
    return { skipped: true, reason: 'ci' };
  }

  const key = `${effectivePlatform}-${effectiveArch}`;
  if (postinstall && !RUSTDESK_ASSETS[key]) {
    console.warn(`[install-remote-desktop] No openbitfun-rustdesk target for ${key}; skipping.`);
    return { skipped: true, reason: 'unsupported-platform' };
  }

  try {
    const rustdesk = await installRustDeskFn({
      dir: installDir,
      env,
      platform: effectivePlatform,
      arch: effectiveArch,
      force,
    });
    return { dir: installDir, rustdesk };
  } catch (error) {
    if (postinstall && env.OPENBITFUN_REQUIRE_REMOTE_DESKTOP_INSTALL !== '1') {
      console.warn(
        `[install-remote-desktop] Warning: ${error.message}\n` +
          '[install-remote-desktop] Continuing pnpm install. Run "pnpm run remote-desktop:install" to retry, or set OPENBITFUN_SKIP_REMOTE_DESKTOP_INSTALL=1 to silence.',
      );
      return { skipped: true, reason: 'download-failed', error: error.message };
    }
    throw error;
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const args = process.argv.slice(2);
  const dirIndex = args.indexOf('--dir');
  const dir = dirIndex >= 0 ? path.resolve(args[dirIndex + 1]) : undefined;
  const targetIndex = args.indexOf('--target');
  const target = targetIndex >= 0 ? args[targetIndex + 1] : null;
  const postinstall = args.includes('--postinstall');
  const force = args.includes('--force');
  ensureRemoteDesktop({ ...(dir ? { dir } : {}), ...(target ? { target } : {}), postinstall, force }).catch(error => {
    console.error(`[install-remote-desktop] ${error.message}`);
    process.exitCode = 1;
  });
}
