// Headless harness verifying the local "Allow remote desktop control" row & password modal
// directly beneath "Allow other devices to control this device" in AccountDevicesPage.
import { mount, platform, Scroll, View } from "nsh";
import type { BackendConnection } from "../../src/backendConnection";
import { installBackendConnection } from "../../src/bridge";
import { installControllerPort } from "../../src/controller/controllerPort";
import { AccountDevicesPage } from "../../src/scenes/AccountDevicesPage";
import { compactLayout, layout, palette } from "../../src/theme";
import { ToastHost } from "../../src/ui/overlays";

// Windows models an enabled setting carried forward with a pre-upgrade
// helper. Linux models access that is on while the OS rejected the password.
let unlockEnabled = platform.os === "windows" || platform.os === "linux";
let hasPassword = unlockEnabled;
let paused = platform.os === "linux";
// Windows also reports an older service once after the first setup.
let updates = platform.os === "windows" ? 2 : 0;
let installed = false;
let failRefresh = false;
let captureAllowed = false;
let inputAllowed = false;

const fakeConn: BackendConnection = {
  kind: "native",
  state: () => "connected",
  error: () => "",
  lastSeq: () => 0,
  async ready() {
    return { version: "2.0.0", platform: platform.os, dataDir: "/tmp" };
  },
  async invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
    if (command === "remote_connect_status") {
      return {
        connections: [],
        relay_connected: false,
        relay_url: null,
        active_method: null,
        clients: [],
        bot_connected: false,
        bot_verbose_mode: false,
        remote_control_allowed: true,
      } as T;
    }
    if (command === "remote_connect_get_methods") {
      return [] as T;
    }
    if (command === "remote_connect_get_form_state") {
      return {} as T;
    }
    if (command === "remote_desktop_local_setup") {
      const action = (args?.request as { action: string }).action;
      if (platform.os === "linux") return "portal_consent" as T;
      if (platform.os !== "macos") return "ready" as T;
      if (action === "request_screen") captureAllowed = true;
      if (action === "request_input") inputAllowed = true;
      return (!captureAllowed ? "needs_screen" : !inputAllowed ? "needs_input" : "ready") as T;
    }
    if (command === "remote_desktop_unlock_status") {
      if (failRefresh) {
        failRefresh = false;
        throw new Error("temporarily unavailable");
      }
      return {
        enabled: unlockEnabled,
        hasPassword,
        supported: true,
        helperReady: installed || paused,
        updateAvailable: installed && updates > 0,
        setupReason: installed ? null : platform.os === "windows"
          ? "unlock_windows_setup_required"
          : platform.os === "linux" ? "unlock_reconfirmation_required" : "unlock_macos_service_required",
        username: "alice",
        platform: platform.os,
        screenLocked: false,
      } as T;
    }
    if (command === "remote_desktop_set_unlock") {
      const req = (args?.request ?? {}) as { enabled?: boolean; password?: string | null };
      if (!req.enabled) {
        unlockEnabled = false;
        hasPassword = false;
      } else {
        if (!req.password && !hasPassword) throw new Error("unlock_password_required");
        // The macOS helper comes up before its Accessibility grant. A retry
        // must only read status and never invoke an installer a second time.
        if (platform.os === "macos" && installed && !req.password) throw new Error("unexpected reinstall");
        failRefresh = platform.os === "macos";
        if (req.password) paused = false;
        updates = Math.max(0, updates - 1);
        installed = true;
        unlockEnabled = true;
        hasPassword = true;
      }
      return {
        enabled: unlockEnabled,
        hasPassword,
        supported: true,
        helperReady: !failRefresh,
        updateAvailable: updates > 0,
        setupReason: failRefresh ? "unlock_macos_accessibility_required" : null,
        username: "alice",
        platform: platform.os,
        screenLocked: false,
      } as T;
    }
    return {} as T;
  },
  subscribe() {
    return () => undefined;
  },
};

installControllerPort(null);
installBackendConnection(fakeConn);

function RemoteUnlockSettingsHarness() {
  return (
    <View
      onLayout={e => compactLayout.set(e.bounds.size.width <= layout.phoneMaxWidth)}
      style={{ flex: 1, backgroundColor: palette().canvas }}
    >
      <Scroll style={{ flex: 1 }}>
        <View style={{ padding: 24 }}>
          <AccountDevicesPage />
        </View>
      </Scroll>
      <ToastHost />
    </View>
  );
}

mount(RemoteUnlockSettingsHarness);
