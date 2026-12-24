// Reproducible real-host WebView2 verification for SessionWhiteboard.
// Runs NSH's Windows host headlessly (--target windows --headless), injects the
// real bundled session-whiteboard.js and mermaid.min.js without preloading
// Mermaid, and verifies:
//   1. Cold start mounted timing (no Mermaid preloaded)
//   2. Parked WebView2 does not intercept clicks underneath
//   3. Warm park + reset reuse across sessions (Session A -> Session B -> Session A)
//   4. Wrapped lazy Mermaid injection (ExecuteScript ordering) succeeds
//
// Usage (Windows with pinned nsh installed via pnpm install):
//   node packages/personal-whiteboard/test/verify-webview2.mjs
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawn } from 'node:child_process';

if (process.platform !== 'win32') {
  console.error('verify-webview2.mjs requires Windows WebView2 (win32).');
  process.exit(1);
}

const here = fileURLToPath(new URL('.', import.meta.url));
const repoRoot = resolve(here, '../../..');
const nshUiDir = resolve(repoRoot, 'src/nsh-ui');
const nshBin = resolve(repoRoot, 'node_modules/.bin/nsh.cmd');
const wbPath = resolve(nshUiDir, 'assets/vendor/session-whiteboard.js');
const mmPath = resolve(nshUiDir, 'assets/vendor/mermaid-11.17.2/mermaid.min.js');

const probeDir = mkdtempSync(join(tmpdir(), 'obf-whiteboard-wv2-'));
try {
  const wb = readFileSync(wbPath, 'utf8');
  const mm = readFileSync(mmPath, 'utf8');
  const posix = (p) => p.replace(/\\/g, '/');

  writeFileSync(
    join(probeDir, 'nsh.json'),
    JSON.stringify(
      {
        name: 'WhiteboardWebViewProbe',
        id: 'com.openbitfun.whiteboard.probe',
        version: '0.1.0',
        capabilities: {
          host: true,
          webview: { hosts: ['*'] },
          windows: true,
        },
      },
      null,
      2,
    ),
  );

  writeFileSync(
    join(probeDir, 'assets.ts'),
    `export const WB_SCRIPT = ${JSON.stringify(wb)};\nexport const MM_SCRIPT = ${JSON.stringify(mm)};\n`,
  );

  writeFileSync(
    join(probeDir, 'App.tsx'),
    `import { cleanup, computed, mount, signal, Text, View } from "nsh";
import { setRendererAssets } from ${JSON.stringify(posix(resolve(nshUiDir, 'src/documentRenderers')))};
import { installBackendConnection } from ${JSON.stringify(posix(resolve(nshUiDir, 'src/bridge')))};
import type { BackendConnection } from ${JSON.stringify(posix(resolve(nshUiDir, 'src/backendConnection')))};
import { SessionWhiteboard, lastWhiteboardStartupMetrics } from ${JSON.stringify(posix(resolve(nshUiDir, 'src/ui/SessionWhiteboard')))};
import { inspectorBoardOwner, pendingBoardDiagram, type BoardOwner } from ${JSON.stringify(posix(resolve(nshUiDir, 'src/sessionWhiteboard')))};
import { WB_SCRIPT, MM_SCRIPT } from "./assets";

const conn: BackendConnection = {
  kind: "tauri",
  state: () => "connected",
  error: () => "",
  lastSeq: () => null,
  ready: async () => ({ version: "probe", platform: "windows", dataDir: null }),
  subscribe: () => () => {},
  fleet: () => null,
  async invoke(command, args) {
    if (command === "read_bundled_renderer_asset") {
      const assetPath = String((args?.request as { assetPath?: string })?.assetPath ?? "");
      if (assetPath.includes("session-whiteboard.js")) return WB_SCRIPT;
      if (assetPath.includes("mermaid.min.js")) return MM_SCRIPT;
      throw new Error("Unknown asset: " + assetPath);
    }
    if (command === "check_path_exists") return false;
    return null;
  },
};

installBackendConnection(conn);
setRendererAssets({
  mermaidScript: "obf-vendor://assets/vendor/mermaid-11.17.2/mermaid.min.js",
  katexScript: "obf-vendor://assets/vendor/katex-0.16.11/katex.min.js",
  katexStyle: "obf-vendor://assets/vendor/katex-0.16.11/katex.css",
  whiteboardScript: "obf-vendor://assets/vendor/session-whiteboard.js",
});

function makeOwner(id: string): BoardOwner {
  return {
    key: "local/" + id,
    title: "Session " + id,
    sessionId: id,
    workspaceId: "ws-1",
    root: "d:/tmp",
    remote: false,
    device: "local",
    file: id + ".excalidraw",
    connection: conn,
  };
}

function Btn(props: { id: string; label: string; onPress: () => void }) {
  return (
    <View
      testID={props.id}
      role="button"
      accessibilityLabel={props.label}
      onPress={props.onPress}
      style={{ paddingHorizontal: 10, paddingVertical: 6, backgroundColor: "#ddd", borderRadius: 4 }}
    >
      <Text>{props.label}</Text>
    </View>
  );
}

function App() {
  const clicked = signal(0);
  const isMounted = signal(false);
  const mermaidDone = signal(false);
  const status = computed(() => (!inspectorBoardOwner() ? "parked" : isMounted() ? "mounted" : "opening"));
  const timer = setInterval(() => {
    const m = lastWhiteboardStartupMetrics();
    if (m) {
      isMounted.set(m.mountedMs !== undefined);
      if (pendingBoardDiagram() === null && m.mermaidLoadedOnDemand) mermaidDone.set(true);
    }
  }, 25);
  cleanup(() => clearInterval(timer));

  return (
    <View style={{ flex: 1, padding: 8 }}>
      <View style={{ flexDirection: "row", gap: 8 }}>
        <Btn id="open-a" label="Open A" onPress={() => { isMounted.set(false); inspectorBoardOwner.set(makeOwner("session-a")); }} />
        <Btn id="open-b" label="Open B" onPress={() => { isMounted.set(false); inspectorBoardOwner.set(makeOwner("session-b")); }} />
        <Btn id="close-board" label="Close" onPress={() => { isMounted.set(false); inspectorBoardOwner.set(null); }} />
        <Btn
          id="insert-mermaid"
          label="Mermaid"
          onPress={() => {
            const owner = inspectorBoardOwner();
            if (owner) {
              mermaidDone.set(false);
              pendingBoardDiagram.set({ owner, source: "graph LR\\n  A[Start] --> B[End]", id: "m-verify-1" });
            }
          }}
        />
      </View>
      <Text testID={"status-" + status()}>{status()}</Text>
      <Text testID={mermaidDone() ? "mermaid-inserted" : "mermaid-idle"}>{mermaidDone() ? "mermaid-done" : "mermaid-idle"}</Text>
      <Text testID={"under-clicked-" + clicked()}>{"clicked:" + clicked()}</Text>
      <View style={{ flex: 1, position: "relative" }}>
        <Btn id="under-parked-btn" label="Under" onPress={() => clicked.set(clicked() + 1)} />
        <View style={{
          position: "absolute",
          left: inspectorBoardOwner() ? 0 : -40000,
          top: 0,
          width: 800,
          height: 500,
          visibility: inspectorBoardOwner() ? "visible" : "hidden",
          pointerEvents: inspectorBoardOwner() ? "auto" : "none",
        }}>
          <SessionWhiteboard />
        </View>
      </View>
    </View>
  );
}

mount(() => <App />);
`,
  );

  writeFileSync(
    join(probeDir, 'verify.test.tsx'),
    `import { expect, open, test } from "nsh/test";

test("real WebView2 cold start, park+reset warm reuse, and wrapped lazy Mermaid", async () => {
  const app = await open("./App.tsx", { width: 1000, height: 700 });
  await app.waitFor("Open A", { timeout: 10000 });
  await app.press("Open A");
  await app.waitFor("id:status-mounted", { timeout: 45000 });
  expect(app.shows("id:mermaid-idle")).toBe(true);

  await app.press("Close");
  await app.waitFor("id:status-parked");
  await app.press("Under");
  await app.waitFor("id:under-clicked-1");

  await app.press("Open B");
  await app.waitFor("id:status-mounted", { timeout: 15000 });

  await app.press("Mermaid");
  await app.waitFor("id:mermaid-inserted", { timeout: 30000 });

  await app.press("Close");
  await app.waitFor("id:status-parked");
  await app.press("Open A");
  await app.waitFor("id:status-mounted", { timeout: 15000 });

  await app.press("Close");
  await app.waitFor("id:status-parked");
  await app.press("Under");
  await app.waitFor("id:under-clicked-2");
});
`,
  );

  const code = await new Promise((resolveExit) => {
    const child = spawn('cmd.exe', ['/c', nshBin, 'test', '--target', 'windows', '--headless', '-v', 'verify.test.tsx'], {
      cwd: probeDir,
      stdio: 'inherit',
      windowsHide: true,
    });
    child.on('exit', (c) => resolveExit(c ?? 1));
  });
  process.exitCode = code;
} finally {
  rmSync(probeDir, { recursive: true, force: true });
}
