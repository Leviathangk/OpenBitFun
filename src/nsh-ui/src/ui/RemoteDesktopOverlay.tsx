// Remote Desktop viewer surface (rendered inside a standalone OS window on Desktop,
// or as a full-viewport overlay on Mobile/Browser) and the controlled-host indicator pill.
//
// Backed by the isolated `openbitfun-rustdesk` sidecar: the NSH toolbar sends typed
// JSON intents directly to the loopback RustDesk Web Viewer via `WebView.postMessage`.

import {
  cleanup,
  effect,
  Keyboard,
  keyboardFrame,
  lifecycle,
  platform,
  safeArea,
  Scroll,
  signal,
  Text,
  View,
  WebView,
  windowSize,
  type JSX,
  type KeyEvent,
  type ViewRef,
  type WebViewRef,
} from "nsh";
import { isAvailable as desktopMenusAvailable, Menu, type MenuItem } from "nsh/desktop";
import { controllerPort } from "../controller/controllerPort";
import { formatCount } from "../format";
import { tr } from "../i18n";
import {
  closeRemoteDesktop,
  disconnectIncomingHostSession,
  failRemoteDesktopViewer,
  installRemoteDesktopWebViewBridge,
  lockAndDisconnect,
  lockRemoteDesktopMouse,
  openRemoteDesktop,
  openRemoteDesktopKeyboard,
  receiveRemoteDesktopViewerEvent,
  remoteDesktopActiveDisplay,
  remoteDesktopAudio,
  remoteDesktopAvailableCodecs,
  remoteDesktopBitrateKbps,
  remoteDesktopCanLock,
  remoteDesktopCanTransferFiles,
  remoteDesktopClipboardSync,
  remoteDesktopDisplays,
  remoteDesktopError,
  remoteDesktopFps,
  remoteDesktopHostAllowUnlock,
  remoteDesktopHostScreenLocked,
  remoteDesktopHostSessions,
  remoteDesktopInputUnavailable,
  remoteDesktopLocking,
  remoteDesktopMouseMode,
  remoteDesktopNativeTouch,
  remoteDesktopNativeWindowAvailable,
  remoteDesktopOpen,
  remoteDesktopPhase,
  remoteDesktopPlatform,
  remoteDesktopPreferredCodec,
  remoteDesktopReconnecting,
  remoteDesktopResolution,
  remoteDesktopRouteTier,
  remoteDesktopSessionId,
  remoteDesktopShowStats,
  remoteDesktopTarget,
  remoteDesktopTouchMode,
  remoteDesktopUnlocking,
  remoteDesktopViewerKeyboardVisible,
  remoteDesktopViewerUrl,
  remoteDesktopViewOnly,
  sendRemoteDesktopShortcut,
  setRemoteDesktopBitrateKbps,
  setRemoteDesktopCodec,
  setRemoteDesktopFps,
  setRemoteDesktopMouseMode,
  setRemoteDesktopResolution,
  setRemoteDesktopTouchMode,
  switchRemoteDesktopAccess,
  switchRemoteDesktopDisplay,
  toggleRemoteDesktopAudio,
  toggleRemoteDesktopClipboardSync,
  toggleRemoteDesktopFiles,
  toggleRemoteDesktopStats,
  unlockRemoteDesktop,
  type RemoteDesktopBitrateKbps,
  type RemoteDesktopCodecChoice,
  type RemoteDesktopFps,
  type RemoteDesktopHostSessionInfo,
  type RemoteDesktopMouseMode,
  type RemoteDesktopResolution,
  type RemoteDesktopRouteTier,
  type RemoteDesktopShortcutId,
  type RemoteDesktopTouchMode,
  type ViewerCommand,
} from "../remoteDesktopStore";
import { compactLayout, elevationShadow, layout, palette, radii, space, textStyle, uiFontWeight } from "../theme";
import { Icon } from "./icons";
import { desktopWheelLineHeight, Spinner } from "./motion";
import { DropdownMenu, ModalDialog, registerEscapeDismiss, type DropdownMenuItem } from "./overlays";
import { Badge, Button, IconButton } from "./primitives";
import { WindowsChromeTitleBar } from "./titleBar";

export interface RemoteDesktopSurfaceWindowHandle {
  titleBarLeft(): number;
  titleBarRight(): number;
  isFullscreen(): boolean;
  toggleFullscreen(): void;
}

function routeTierLabel(tier: RemoteDesktopRouteTier): string {
  switch (tier) {
    case "direct_lan":
      return tr("remoteDesktop.route.lan");
    case "direct_wan":
      return tr("remoteDesktop.route.p2p");
    case "relayed_peer":
      return tr("remoteDesktop.route.relayedPeer");
    case "relayed_server":
      return tr("remoteDesktop.route.relayedServer");
    default:
      return tr("remoteDesktop.route.connecting");
  }
}

function routeTierTone(tier: RemoteDesktopRouteTier): "success" | "warning" | "neutral" {
  if (tier === "direct_lan" || tier === "direct_wan") return "success";
  if (tier === "relayed_server") return "warning";
  return "neutral";
}

function resolutionShortLabel(res: RemoteDesktopResolution): string {
  switch (res) {
    case "window":
      return tr("remoteDesktop.resolution.windowShort");
    case "720p":
      return "720p";
    case "1080p":
      return "1080p";
    case "1440p":
      return "2K";
    case "4k":
      return "4K";
  }
}

function resolutionMenuLabel(res: RemoteDesktopResolution): string {
  switch (res) {
    case "window":
      return tr("remoteDesktop.resolution.window");
    case "720p":
      return "720p (1280×720)";
    case "1080p":
      return "1080p (1920×1080)";
    case "1440p":
      return "2K (2560×1440)";
    case "4k":
      return "4K (3840×2160)";
  }
}

function bitrateShortLabel(kbps: RemoteDesktopBitrateKbps): string {
  return `${Math.round(kbps / 1000)}M`;
}

function bitrateMenuLabel(kbps: RemoteDesktopBitrateKbps): string {
  return `${Math.round(kbps / 1000)} Mbps`;
}

function codecMenuLabel(codec: RemoteDesktopCodecChoice): string {
  switch (codec) {
    case "auto":
      return "Auto";
    case "hevc":
      return "H.265 / HEVC";
    case "h264":
      return "H.264 / AVC";
    case "vp9":
      return "VP9";
    case "vp8":
      return "VP8";
    case "av1":
      return "AV1";
    case "jpeg":
      return "JPEG";
  }
}

function mouseModeLabel(mode: RemoteDesktopMouseMode): string {
  switch (mode) {
    case "follow":
      return tr("remoteDesktop.mouseMode.follow");
    case "relative":
      return tr("remoteDesktop.mouseMode.relative");
    case "localCursor":
      return tr("remoteDesktop.mouseMode.localCursor");
  }
}

function touchModeLabel(mode: RemoteDesktopTouchMode): string {
  switch (mode) {
    case "pointAndDrag":
      return tr("remoteDesktop.touchMode.pointAndDrag");
    case "mouseRelative":
      return tr("remoteDesktop.touchMode.mouseRelative");
    case "touch":
      return tr("remoteDesktop.touchMode.touch");
    case "tablet":
      return tr("remoteDesktop.touchMode.tablet");
    case "localCursor":
      return tr("remoteDesktop.touchMode.localCursor");
  }
}

const RESOLUTIONS: readonly RemoteDesktopResolution[] = ["window", "720p", "1080p", "1440p", "4k"];
const FPS_OPTIONS: readonly RemoteDesktopFps[] = [15, 30, 60, 120];
const BITRATE_OPTIONS: readonly RemoteDesktopBitrateKbps[] = [2000, 4000, 8000, 15000, 30000];
const MOUSE_MODES: readonly RemoteDesktopMouseMode[] = ["follow", "relative", "localCursor"];
const RUSTDESK_TOUCH_MODES: readonly RemoteDesktopTouchMode[] = ["pointAndDrag", "mouseRelative"];
const TABLET_TOUCH_MODES: readonly RemoteDesktopTouchMode[] = [...RUSTDESK_TOUCH_MODES, "tablet"];

export function RemoteDesktopSurface(props: {
  nativeWindow?: boolean;
  getHandle?: () => RemoteDesktopSurfaceWindowHandle | null;
  onClose?: () => void;
}): JSX.Element {
  const os = platform.os;
  let webViewRef: WebViewRef | undefined;
  const post = (intent: ViewerCommand) => {
    if (intent.type === "keyboard" && os === "android") {
      webViewRef?.focus();
    }
    webViewRef?.postMessage(JSON.stringify(intent));
  };

  const displayMenuOpen = signal(false);
  const controlsMenuOpen = signal(false);
  const lockSession = signal<string | null>(null);
  const askToLock = () => {
    controlsMenuOpen.set(false);
    if (remoteDesktopCanLock()) lockSession.set(remoteDesktopSessionId());
  };
  effect(() => {
    if (!remoteDesktopCanLock() || remoteDesktopSessionId() !== lockSession()) lockSession.set(null);
  });
  const toolbarCollapsed = signal(false);
  const displayAnchor = signal<ViewRef | null>(null);
  const controlsAnchor = signal<ViewRef | null>(null);

  const isMobileSurface = () =>
    !props.nativeWindow &&
    (compactLayout() || controllerPort()?.kind === "native" || os === "ios" || os === "android" || platform.name === "harmonyos");
  const compactToolbar = () => isMobileSurface() && compactLayout();
  const useNativeWindowMenu = () => Boolean(props.nativeWindow) && desktopMenusAvailable;

  let viewport: ViewRef | undefined;
  const keySession = signal<string | null>(null);
  const androidViewport = () =>
    os === "android" &&
    controllerPort()?.kind === "native" &&
    remoteDesktopOpen() &&
    !remoteDesktopViewOnly() &&
    remoteDesktopPhase() === "connected" &&
    !remoteDesktopReconnecting();
  const captureViewportKeys = () =>
    androidViewport() &&
    !!keySession() &&
    keySession() === remoteDesktopSessionId() &&
    lifecycle() === "active" &&
    !controlsMenuOpen() &&
    !displayMenuOpen() &&
    !lockSession() &&
    keyboardFrame().height === 0;
  const forwardViewportKey = (event: KeyEvent, down: boolean) => {
    if (!captureViewportKeys() || !event.defaultPrevented || event.isComposing) return;
    if (event.cancelled) return post({ type: "release" });
    const m = event.modifiers;
    post({
      type: "hardwareKey",
      down,
      key: event.key,
      code: event.code,
      repeat: event.repeat,
      ctrlKey: m.control,
      shiftKey: m.shift,
      altKey: m.alt,
      metaKey: m.platform,
    });
  };
  const viewportKeys =
    os !== "android"
      ? {}
      : {
          ref: (node: ViewRef) => {
            viewport = node;
          },
          onFocus: () => {
            if (androidViewport()) keySession.set(remoteDesktopSessionId());
          },
          onBlur: () => {
            if (captureViewportKeys()) post({ type: "release" });
            keySession.set(null);
          },
          onKeyDown: (event: KeyEvent) => forwardViewportKey(event, true),
          onKeyUp: (event: KeyEvent) => forwardViewportKey(event, false),
        };

  const unregisterEsc = registerEscapeDismiss(() => {
    if (displayMenuOpen()) {
      displayMenuOpen.set(false);
      return true;
    }
    if (controlsMenuOpen()) {
      controlsMenuOpen.set(false);
      return true;
    }
    return false;
  });

  installRemoteDesktopWebViewBridge({ sendViewerCommand: post });

  cleanup(() => {
    unregisterEsc();
    installRemoteDesktopWebViewBridge(null);
  });

  const isFullscreen = () => props.getHandle?.()?.isFullscreen() ?? false;
  const hasWindowsTitleBar = () => Boolean(props.nativeWindow) && os === "windows" && !isFullscreen();
  const leftInset = () => {
    if (isMobileSurface()) return Math.max(space.sm, safeArea().left + space.xs);
    if (!props.nativeWindow || os !== "macos" || isFullscreen()) return space.md;
    const left = props.getHandle?.()?.titleBarLeft() ?? 0;
    return left > 0 ? Math.max(layout.trafficLightInset, Math.ceil(left) + space.sm) : layout.trafficLightInset;
  };
  const rightInset = () => {
    if (isMobileSurface()) return Math.max(space.sm, safeArea().right + space.xs);
    if (!props.nativeWindow || os === "macos" || hasWindowsTitleBar()) return space.md;
    const right = props.getHandle?.()?.titleBarRight() ?? 0;
    return right > 0 ? Math.max(space.md, Math.ceil(right) + space.sm) : space.md;
  };
  const topSafeInset = () => (isMobileSurface() ? safeArea().top : 0);
  const bottomSafeInset = () => {
    if (!isMobileSurface()) return 0;
    return os === "android" || platform.name === "harmonyos" ? safeArea().bottom : 0;
  };
  const syncKeyboardInset = () => {
    if (os !== "android") return;
    post({ type: "keyboardInset", bottom: Math.max(0, keyboardFrame().height - bottomSafeInset()) });
  };
  effect(syncKeyboardInset);

  const windowTitle = () => {
    const name = remoteDesktopTarget()?.deviceName?.trim();
    return name ? `${name} · ${tr("device.remoteDesktop")}` : tr("device.remoteDesktop");
  };

  const handleClose = () => {
    if (props.onClose) {
      props.onClose();
    } else {
      void closeRemoteDesktop();
    }
  };

  const handleReconnect = () => {
    const t = remoteDesktopTarget();
    if (t) void openRemoteDesktop(t.deviceId, t.deviceName, { forceReconnect: true });
  };
  const handleViewOnly = () => {
    const t = remoteDesktopTarget();
    if (t) void openRemoteDesktop(t.deviceId, t.deviceName, { viewOnly: true });
  };

  const displayTriggerLabel = () => {
    const res = resolutionShortLabel(remoteDesktopResolution());
    const fps = remoteDesktopFps();
    if (isMobileSurface()) return `${res} · ${fps}`;
    return `${res} · ${fps}fps · ${bitrateShortLabel(remoteDesktopBitrateKbps())}`;
  };

  const codecOptions = (): RemoteDesktopCodecChoice[] => ["auto", ...remoteDesktopAvailableCodecs()];

  const monitors = () =>
    remoteDesktopDisplays().length > 1 || remoteDesktopPhase() === "select_display"
      ? remoteDesktopDisplays().map((d, i) => ({
          id: "rd-monitor-" + d.id,
          label: tr("remoteDesktop.monitor", { index: String(i + 1) }) + "  " + d.name,
          checked: remoteDesktopPhase() !== "select_display" && remoteDesktopActiveDisplay() === d.id,
          onSelect: () => {
            displayMenuOpen.set(false);
            switchRemoteDesktopDisplay(d.id);
          },
        }))
      : [];

  const displayNativeMenuItems = (): MenuItem[] => [
    ...monitors(),
    { label: tr("remoteDesktop.resolution"), disabled: true },
    ...RESOLUTIONS.map((res) => ({
      label: resolutionMenuLabel(res),
      checked: remoteDesktopResolution() === res,
      onSelect: () => setRemoteDesktopResolution(res),
    })),
    { type: "separator" },
    { label: tr("remoteDesktop.fps"), disabled: true },
    ...FPS_OPTIONS.map((fps) => ({
      label: `${fps} fps`,
      checked: remoteDesktopFps() === fps,
      onSelect: () => setRemoteDesktopFps(fps),
    })),
    { type: "separator" },
    { label: tr("remoteDesktop.bitrate"), disabled: true },
    ...BITRATE_OPTIONS.map((kbps) => ({
      label: bitrateMenuLabel(kbps),
      checked: remoteDesktopBitrateKbps() === kbps,
      onSelect: () => setRemoteDesktopBitrateKbps(kbps),
    })),
    { type: "separator" },
    ...codecOptions().map((codec) => ({
      label: codecMenuLabel(codec),
      checked: remoteDesktopPreferredCodec() === codec,
      onSelect: () => setRemoteDesktopCodec(codec),
    })),
  ];

  const displayDropdownItems = (): DropdownMenuItem[] => [
    ...monitors().map((item) => ({ ...item, active: item.checked })),
    { id: "rd-hdr-res", label: tr("remoteDesktop.resolution"), header: true },
    ...RESOLUTIONS.map((res) => ({
      id: `rd-res-${res}`,
      label: resolutionMenuLabel(res),
      active: remoteDesktopResolution() === res,
      onSelect: () => {
        displayMenuOpen.set(false);
        setRemoteDesktopResolution(res);
      },
    })),
    { id: "rd-hdr-fps", label: tr("remoteDesktop.fps"), header: true, separator: true },
    ...FPS_OPTIONS.map((fps) => ({
      id: `rd-fps-${fps}`,
      label: `${fps} fps`,
      active: remoteDesktopFps() === fps,
      onSelect: () => {
        displayMenuOpen.set(false);
        setRemoteDesktopFps(fps);
      },
    })),
    { id: "rd-hdr-bitrate", label: tr("remoteDesktop.bitrate"), header: true, separator: true },
    ...BITRATE_OPTIONS.map((kbps) => ({
      id: `rd-bitrate-${kbps}`,
      label: bitrateMenuLabel(kbps),
      active: remoteDesktopBitrateKbps() === kbps,
      onSelect: () => {
        displayMenuOpen.set(false);
        setRemoteDesktopBitrateKbps(kbps);
      },
    })),
    ...codecOptions().map((codec, idx) => ({
      id: `rd-codec-${codec}`,
      label: codecMenuLabel(codec),
      active: remoteDesktopPreferredCodec() === codec,
      separator: idx === 0,
      onSelect: () => {
        displayMenuOpen.set(false);
        setRemoteDesktopCodec(codec);
      },
    })),
  ];

  const sessionLabel = () =>
    [
      routeTierLabel(remoteDesktopRouteTier()),
      tr(remoteDesktopViewOnly() ? "remoteDesktop.viewOnly" : "remoteDesktop.controlMode"),
    ].join(" · ");

  const statsItem = () => ({
    id: "rd-show-stats",
    label: tr("remoteDesktop.showStats"),
    checked: remoteDesktopShowStats(),
    onSelect: toggleRemoteDesktopStats,
  });
  const reconnectItem = () => ({
    id: "rd-reconnect",
    label: tr("remoteDesktop.reconnect"),
    checked: false,
    onSelect: handleReconnect,
  });
  const mediaControls = () => [
    {
      id: "rd-view-only",
      label: tr("remoteDesktop.viewOnly"),
      checked: remoteDesktopViewOnly(),
      onSelect: switchRemoteDesktopAccess,
    },
    {
      id: "rd-audio",
      label: tr("remoteDesktop.audio"),
      checked: remoteDesktopAudio(),
      onSelect: toggleRemoteDesktopAudio,
    },
    {
      id: "rd-fit",
      label: tr("remoteDesktop.fit"),
      checked: false,
      onSelect: () => post({ type: "resetZoom" }),
    },
    ...(remoteDesktopViewOnly() ? [statsItem(), reconnectItem()] : []),
  ];

  const shortcutItem = (action: RemoteDesktopShortcutId, label: string) => ({
    id: "rd-key-" + action,
    testID: "rd-key-" + action,
    label,
    onSelect: () => {
      controlsMenuOpen.set(false);
      if (androidViewport()) viewport?.focus();
      sendRemoteDesktopShortcut(action);
    },
  });

  const shortcuts = () => {
    const mac = remoteDesktopPlatform() === "macos";
    const items: [RemoteDesktopShortcutId, string][] = [
      ...(mac ? [] : ([["ctrl_alt_del", "Ctrl+Alt+Del"]] as [RemoteDesktopShortcutId, string][])),
      ["win", mac ? "Mission Control" : tr("remoteDesktop.shortcut.win")],
      ["task_manager", mac ? "⌘ ⌥ Esc" : tr("remoteDesktop.shortcut.taskManager")],
      ["alt_tab", mac ? "⌘ Tab" : tr("remoteDesktop.shortcut.altTab")],
      ["print_screen", mac ? "⌘ ⇧ 3" : tr("remoteDesktop.shortcut.printScreen")],
      ["copy", tr("common.copy")],
      ["paste", tr("common.paste")],
      ["select_all", mac ? "⌘ A" : "Ctrl+A"],
      ["undo", mac ? "⌘ Z" : "Ctrl+Z"],
      ["run", mac ? "⌘ Space" : "Win+R"],
      ["desktop", mac ? "F11" : "Win+D"],
      ["escape", "Esc"],
      ["tab", "Tab"],
      ["delete", "Del"],
    ];
    return items.map(([action, label]) => shortcutItem(action, label));
  };

  const interactiveNativeMenuItems = (): MenuItem[] => [
    ...(remoteDesktopCanTransferFiles()
      ? [
          {
            label: tr("remoteDesktop.files.title"),
            onSelect: () => toggleRemoteDesktopFiles(),
          },
          { type: "separator" as const },
        ]
      : []),
    { label: tr("remoteDesktop.mouseMode"), disabled: true },
    ...MOUSE_MODES.map((mode) => ({
      label: mouseModeLabel(mode),
      checked: remoteDesktopMouseMode() === mode,
      onSelect: () => setRemoteDesktopMouseMode(mode),
    })),
    { type: "separator" },
    { label: tr("remoteDesktop.lockMouse"), onSelect: () => lockRemoteDesktopMouse() },
    {
      label: tr("remoteDesktop.clipboardSync"),
      checked: remoteDesktopClipboardSync(),
      onSelect: () => void toggleRemoteDesktopClipboardSync(),
    },
    statsItem(),
    { label: tr("remoteDesktop.shortcuts"), submenu: shortcuts() },
    ...(remoteDesktopHostAllowUnlock() && remoteDesktopHostScreenLocked()
      ? [
          { type: "separator" as const },
          { label: tr("remoteDesktop.unlockDevice"), onSelect: () => void unlockRemoteDesktop() },
        ]
      : []),
    { type: "separator" },
    reconnectItem(),
    ...(remoteDesktopCanLock()
      ? [{ label: tr("remoteDesktop.lockAndDisconnect"), onSelect: askToLock, disabled: remoteDesktopLocking() }]
      : []),
  ];

  const controlsNativeMenuItems = (): MenuItem[] => [
    { label: sessionLabel(), disabled: true },
    ...mediaControls(),
    ...(remoteDesktopViewOnly() ? [] : interactiveNativeMenuItems()),
  ];

  const controlsDropdownItems = (): DropdownMenuItem[] => {
    const mobile = isMobileSurface();
    const items: DropdownMenuItem[] = [
      { id: "rd-session-mode", label: sessionLabel(), header: true },
      ...mediaControls().map((item) => ({
        ...item,
        testID: item.id,
        active: item.checked,
        onSelect: () => {
          controlsMenuOpen.set(false);
          item.onSelect();
        },
      })),
    ];
    if (remoteDesktopViewOnly()) return items;

    const clipboardItem: DropdownMenuItem = {
      id: "rd-clipboard-sync",
      testID: "rd-clipboard-sync",
      label: tr("remoteDesktop.clipboardSync"),
      active: remoteDesktopClipboardSync(),
      onSelect: () => {
        controlsMenuOpen.set(false);
        void toggleRemoteDesktopClipboardSync();
      },
    };
    if (mobile) items.push(clipboardItem);
    if (remoteDesktopCanTransferFiles()) {
      items.push({
        id: "rd-files-drawer",
        testID: "rd-files-drawer",
        label: tr("remoteDesktop.files.title"),
        icon: "files",
        onSelect: () => {
          controlsMenuOpen.set(false);
          toggleRemoteDesktopFiles();
        },
      });
    }

    if (mobile) {
      const selected = remoteDesktopTouchMode();
      const active =
        selected === "touch" ? "pointAndDrag" : selected === "localCursor" ? "mouseRelative" : selected;
      items.push(
        { id: "rd-hdr-touch", label: tr("remoteDesktop.touchMode"), header: true },
        ...(remoteDesktopNativeTouch() ? TABLET_TOUCH_MODES : RUSTDESK_TOUCH_MODES).map((mode) => ({
          id: `rd-touch-${mode}`,
          testID: `rd-touch-${mode}`,
          label: touchModeLabel(mode),
          active: active === mode,
          onSelect: () => {
            controlsMenuOpen.set(false);
            setRemoteDesktopTouchMode(mode);
          },
        })),
        {
          id: "rd-open-keyboard",
          label: tr("remoteDesktop.keyboard"),
          icon: "keyboard",
          separator: true,
          onSelect: () => {
            controlsMenuOpen.set(false);
            openRemoteDesktopKeyboard();
          },
        },
      );
    } else {
      items.push(
        { id: "rd-hdr-mouse", label: tr("remoteDesktop.mouseMode"), header: true },
        ...MOUSE_MODES.map((mode) => ({
          id: `rd-mouse-${mode}`,
          label: mouseModeLabel(mode),
          active: remoteDesktopMouseMode() === mode,
          onSelect: () => {
            controlsMenuOpen.set(false);
            setRemoteDesktopMouseMode(mode);
          },
        })),
        {
          id: "rd-lock-mouse",
          label: tr("remoteDesktop.lockMouse"),
          separator: true,
          onSelect: () => {
            controlsMenuOpen.set(false);
            lockRemoteDesktopMouse();
          },
        },
      );
    }

    if (remoteDesktopHostAllowUnlock() && remoteDesktopHostScreenLocked()) {
      items.push({
        id: "rd-unlock-device",
        label: tr("remoteDesktop.unlockDevice"),
        icon: "key",
        separator: mobile,
        onSelect: () => {
          controlsMenuOpen.set(false);
          void unlockRemoteDesktop();
        },
      });
    }

    if (remoteDesktopCanLock()) {
      items.push({
        id: "rd-lock-and-disconnect",
        testID: "rd-lock-and-disconnect",
        label: tr("remoteDesktop.lockAndDisconnect"),
        separator: true,
        disabled: remoteDesktopLocking(),
        onSelect: askToLock,
      });
    }
    if (!mobile) items.push(clipboardItem);
    items.push(
      {
        id: "rd-show-stats",
        label: tr("remoteDesktop.showStats"),
        active: remoteDesktopShowStats(),
        onSelect: () => {
          controlsMenuOpen.set(false);
          toggleRemoteDesktopStats();
        },
      },
      { id: "rd-hdr-shortcuts", label: tr("remoteDesktop.shortcuts"), header: true, separator: true },
      ...shortcuts(),
    );

    if (mobile) {
      items.push({
        id: "rd-hide-toolbar",
        label: tr("remoteDesktop.hideToolbar"),
        icon: "chevron-up",
        separator: true,
        onSelect: () => {
          controlsMenuOpen.set(false);
          toolbarCollapsed.set(true);
        },
      });
    }

    items.push({
      id: "rd-reconnect",
      label: tr("remoteDesktop.reconnect"),
      icon: "refresh",
      separator: !mobile,
      onSelect: () => {
        controlsMenuOpen.set(false);
        handleReconnect();
      },
    });
    return items;
  };

  const dismissViewerKeyboard = () => {
    if (!isMobileSurface()) return;
    post({ type: "keyboard", visible: false });
    if (keyboardFrame().height > 0) {
      webViewRef?.blur();
      Keyboard.dismiss();
    }
  };

  const openDisplayMenu = () => {
    if (useNativeWindowMenu()) {
      void Menu.popup(displayNativeMenuItems());
      return;
    }
    dismissViewerKeyboard();
    controlsMenuOpen.set(false);
    displayMenuOpen.update((v) => !v);
  };

  const openControlsMenu = () => {
    if (useNativeWindowMenu()) {
      void Menu.popup(controlsNativeMenuItems());
      return;
    }
    dismissViewerKeyboard();
    displayMenuOpen.set(false);
    controlsMenuOpen.update((v) => !v);
  };

  return (
    <View
      testID="remote-desktop-surface"
      accessibilityLabel="remote-desktop-surface"
      style={{
        flex: 1,
        minWidth: 0,
        minHeight: 0,
        flexDirection: "column",
        paddingTop: toolbarCollapsed() && remoteDesktopPhase() === "connected" ? topSafeInset() : 0,
        paddingBottom: bottomSafeInset(),
        backgroundColor: palette().canvas,
      }}
    >
      <If when={hasWindowsTitleBar()}>
        <WindowsChromeTitleBar testID="remote-desktop-windows-title-bar" title={windowTitle} />
      </If>

      <If when={!toolbarCollapsed() || remoteDesktopPhase() !== "connected"}>
        <View
          testID="remote-desktop-toolbar"
          desktop={props.nativeWindow && !hasWindowsTitleBar() ? { windowDrag: true } : undefined}
          style={{
            minHeight: layout.topBarHeight + topSafeInset(),
            flexShrink: 0,
            paddingTop: topSafeInset(),
            paddingLeft: leftInset(),
            paddingRight: rightInset(),
            flexDirection: "row",
            alignItems: "center",
            justifyContent: "space-between",
            backgroundColor: palette().chromeBg,
            borderBottomWidth: 1,
            borderBottomColor: palette().borderSubtle,
            gap: space.xs,
          }}
        >
          <View style={{ flexDirection: "row", alignItems: "center", gap: space.xs, flexShrink: 1, minWidth: 0 }}>
            <If when={!compactToolbar()}>
              <Icon name="monitor" size={14} color={palette().textSecondary} />
            </If>
            <Text
              style={{
                ...textStyle("label", { color: palette().text }),
                fontWeight: uiFontWeight("600"),
                flexShrink: 1,
                minWidth: 0,
                numberOfLines: 1,
                textOverflow: "ellipsis",
              }}
            >
              {remoteDesktopTarget()?.deviceName ?? tr("device.remoteDesktop")}
            </Text>
            <If when={remoteDesktopViewOnly()}>
              <View testID="remote-desktop-view-only" style={{ flexShrink: 0 }}>
                <Badge label={tr("remoteDesktop.viewOnly")} tone="accent" size={isMobileSurface() ? "xs" : "sm"} />
              </View>
            </If>
            <If
              when={
                (!compactToolbar() || !remoteDesktopViewOnly()) &&
                (!isMobileSurface() || remoteDesktopRouteTier() !== "unknown")
              }
            >
              <Badge
                label={routeTierLabel(remoteDesktopRouteTier())}
                tone={routeTierTone(remoteDesktopRouteTier())}
                size={isMobileSurface() ? "xs" : "sm"}
              />
            </If>
          </View>

          <View style={{ flexDirection: "row", alignItems: "center", gap: space.xs, flexShrink: 0 }}>
            <If
              when={
                remoteDesktopPhase() === "connected" &&
                !remoteDesktopViewOnly() &&
                remoteDesktopHostAllowUnlock() &&
                remoteDesktopHostScreenLocked()
              }
            >
              <If
                when={compactToolbar()}
                else={
                  <Button
                    testID="remote-desktop-unlock-button"
                    label={tr("remoteDesktop.unlockDevice")}
                    leadingIcon="key"
                    variant="secondary"
                    size="sm"
                    loading={remoteDesktopUnlocking()}
                    onPress={() => void unlockRemoteDesktop()}
                  />
                }
              >
                <IconButton
                  testID="remote-desktop-unlock-button"
                  icon="key"
                  size="sm"
                  loading={remoteDesktopUnlocking()}
                  accessibilityLabel={tr("remoteDesktop.unlockDevice")}
                  tooltip={tr("remoteDesktop.unlockDevice")}
                  onPress={() => void unlockRemoteDesktop()}
                />
              </If>
            </If>

            <If
              when={
                isMobileSurface() &&
                !remoteDesktopViewOnly() &&
                !remoteDesktopViewerKeyboardVisible() &&
                remoteDesktopPhase() === "connected"
              }
            >
              <IconButton
                testID="remote-desktop-keyboard-button"
                icon="keyboard"
                size="sm"
                accessibilityLabel={tr("remoteDesktop.keyboard")}
                tooltip={tr("remoteDesktop.keyboard")}
                onPress={() => openRemoteDesktopKeyboard()}
              />
            </If>

            <If when={remoteDesktopCanTransferFiles()}>
              <IconButton
                testID="remote-desktop-files"
                icon="files"
                size="sm"
                accessibilityLabel={tr("remoteDesktop.files.title")}
                tooltip={tr("remoteDesktop.files.title")}
                onPress={() => toggleRemoteDesktopFiles()}
              />
            </If>

            <View ref={(node) => displayAnchor.set(node)}>
              <If
                when={compactToolbar()}
                else={
                  <Button
                    testID="remote-desktop-display-menu"
                    label={displayTriggerLabel()}
                    variant="ghost"
                    size="sm"
                    trailingIcon="chevron-down"
                    tooltip={tr("remoteDesktop.displaySettings")}
                    accessibilityLabel={tr("remoteDesktop.displaySettings")}
                    onPress={openDisplayMenu}
                  />
                }
              >
                <IconButton
                  testID="remote-desktop-display-menu"
                  icon="monitor"
                  size="sm"
                  tooltip={tr("remoteDesktop.displaySettings")}
                  accessibilityLabel={tr("remoteDesktop.displaySettings")}
                  onPress={openDisplayMenu}
                />
              </If>
            </View>
            <If when={!useNativeWindowMenu()}>
              <DropdownMenu
                open={displayMenuOpen()}
                anchor={displayAnchor()}
                align="end"
                onClose={() => displayMenuOpen.set(false)}
                items={displayDropdownItems()}
              />
            </If>

            <View ref={(node) => controlsAnchor.set(node)}>
              <IconButton
                testID="remote-desktop-controls-menu"
                icon="sliders"
                size="sm"
                accessibilityLabel={tr("remoteDesktop.controls")}
                tooltip={tr("remoteDesktop.controls")}
                onPress={openControlsMenu}
              />
            </View>
            <If when={!useNativeWindowMenu()}>
              <DropdownMenu
                open={controlsMenuOpen()}
                anchor={controlsAnchor()}
                align="end"
                onClose={() => controlsMenuOpen.set(false)}
                items={controlsDropdownItems()}
              />
            </If>

            <If when={Boolean(props.nativeWindow)}>
              <IconButton
                icon="maximize"
                size="sm"
                accessibilityLabel={tr("shell.menu.zoom")}
                onPress={() => props.getHandle?.()?.toggleFullscreen()}
              />
            </If>

            <If
              when={compactToolbar()}
              else={
                <Button label={tr("remoteDesktop.disconnect")} variant="danger" size="sm" onPress={handleClose} />
              }
            >
              <IconButton
                testID="remote-desktop-disconnect"
                icon="close"
                size="sm"
                tone="danger"
                accessibilityLabel={tr("remoteDesktop.disconnect")}
                tooltip={tr("remoteDesktop.disconnect")}
                onPress={handleClose}
              />
            </If>
          </View>
        </View>
      </If>

      <If when={remoteDesktopPhase() === "connected" && remoteDesktopRouteTier() === "relayed_server"}>
        <View
          style={{
            flexShrink: 0,
            paddingVertical: space.xs,
            paddingLeft: isMobileSurface() ? leftInset() : space.md,
            paddingRight: isMobileSurface() ? rightInset() : space.md,
            backgroundColor: palette().surfaceElevated,
            borderBottomWidth: 1,
            borderBottomColor: palette().borderSubtle,
          }}
        >
          <Text
            testID="remote-desktop-relay-notice"
            style={{ ...textStyle("caption", { color: palette().textSecondary }), textAlign: "center" }}
          >
            {tr("remoteDesktop.relayedServerNotice")}
          </Text>
        </View>
      </If>

      <ModalDialog
        open={lockSession() !== null}
        title={tr("remoteDesktop.lockAndDisconnect")}
        size="sm"
        accessibilityLabel="remote-lock-confirmation"
        onClose={() => lockSession.set(null)}
        footer={
          <View style={{ flex: 1, flexDirection: "row", alignItems: "center", justifyContent: "flex-end", gap: space.sm }}>
            <Button
              testID="rd-lock-cancel"
              label={tr("common.cancel")}
              size="sm"
              variant="ghost"
              onPress={() => lockSession.set(null)}
            />
            <Button
              testID="rd-lock-confirm"
              label={tr("remoteDesktop.lockAndDisconnect")}
              variant="primary"
              size="sm"
              loading={remoteDesktopLocking()}
              disabled={!remoteDesktopCanLock() || remoteDesktopLocking()}
              onPress={() => {
                const id = lockSession();
                lockSession.set(null);
                if (id) void lockAndDisconnect(id);
              }}
            />
          </View>
        }
      >
        <Text style={textStyle("body")}>
          {tr("remoteDesktop.lockConfirm", { device: remoteDesktopTarget()?.deviceName || tr("device.remoteDesktop") })}
        </Text>
      </ModalDialog>

      <View
        {...viewportKeys}
        focusable={androidViewport() || undefined}
        captureKeys={captureViewportKeys() ? "all" : undefined}
        style={{
          flex: 1,
          minWidth: 0,
          minHeight: 0,
          position: "relative",
          backgroundColor: palette().canvas,
        }}
      >
        <If when={remoteDesktopViewerUrl()}>
          {(url) => (
            <WebView
              ref={(node) => {
                webViewRef = node;
              }}
              accessibilityLabel="remote-desktop-webview"
              src={url()}
              allowNavigation={["127.0.0.1"]}
              javaScriptEnabled={true}
              incognito={true}
              scrollable={false}
              onMessage={(event) => receiveRemoteDesktopViewerEvent(event.data)}
              onError={() => {
                if (remoteDesktopViewerUrl() === url()) failRemoteDesktopViewer("viewer_load_failed");
              }}
              onLoad={() => {
                syncKeyboardInset();
                post({ type: "state" });
              }}
              style={{
                flex: 1,
                minWidth: 0,
                minHeight: 0,
                alignSelf: "stretch",
                backgroundColor: palette().canvas,
              }}
            />
          )}
        </If>

        <If when={toolbarCollapsed() && remoteDesktopPhase() === "connected"}>
          <View
            style={{
              position: "absolute",
              top: space.xs,
              right: rightInset(),
              zIndex: 10,
              flexDirection: "row",
              alignItems: "center",
              gap: space.xs,
              padding: space.xs,
              borderRadius: radii.pill,
              backgroundColor: palette().glassOverlayBg,
              borderWidth: 1,
              borderColor: palette().borderSubtle,
              boxShadow: elevationShadow(2),
            }}
          >
            <If when={!remoteDesktopViewOnly() && !remoteDesktopViewerKeyboardVisible()}>
              <IconButton
                icon="keyboard"
                size="sm"
                accessibilityLabel={tr("remoteDesktop.keyboard")}
                onPress={() => openRemoteDesktopKeyboard()}
              />
            </If>
            <IconButton
              testID="remote-desktop-show-toolbar"
              icon="chevron-down"
              size="sm"
              accessibilityLabel={tr("remoteDesktop.showToolbar")}
              onPress={() => toolbarCollapsed.set(false)}
            />
          </View>
        </If>

        <If when={remoteDesktopPhase() === "connecting" || remoteDesktopPhase() === "select_display" || remoteDesktopPhase() === "error"}>
          <View
            accessibilityLabel={`remote-desktop-state-${remoteDesktopPhase()}`}
            style={{
              position: "absolute",
              left: 0,
              right: 0,
              top: 0,
              bottom: 0,
              alignItems: "center",
              justifyContent: "center",
              gap: space.md,
              padding: space.xxl,
              backgroundColor: palette().canvas,
            }}
          >
            <If when={remoteDesktopPhase() === "connecting"}>
              <Spinner size={18} />
              <Text style={{ ...textStyle("body", { color: palette().text }) }}>
                {tr(remoteDesktopReconnecting() ? "remoteDesktop.reconnecting" : "remoteDesktop.connecting", {
                  device: remoteDesktopTarget()?.deviceName ?? "",
                })}
              </Text>
              <Text style={{ ...textStyle("caption", { color: palette().textMuted }) }}>
                {`${displayTriggerLabel()} · ${routeTierLabel(remoteDesktopRouteTier())}`}
              </Text>
            </If>

            <If when={remoteDesktopPhase() === "select_display"}>
              <Text style={{ ...textStyle("sectionTitle", { color: palette().text }) }}>
                {tr("remoteDesktop.displayLost")}
              </Text>
              <Text style={{ ...textStyle("body", { color: palette().textSecondary }), maxWidth: 420, textAlign: "center" }}>
                {tr(remoteDesktopDisplays().length ? "remoteDesktop.displayLostHint" : "remoteDesktop.noDisplays")}
              </Text>
              <View style={{ flexDirection: "row", gap: space.sm }}>
                <If when={remoteDesktopDisplays().length > 0}>
                  <Button
                    testID="remote-desktop-select-monitor"
                    label={tr("remoteDesktop.selectDisplay")}
                    variant="primary"
                    size="sm"
                    onPress={openDisplayMenu}
                  />
                </If>
                <Button label={tr("remoteDesktop.disconnect")} variant="ghost" size="sm" onPress={handleClose} />
              </View>
            </If>

            <If when={remoteDesktopPhase() === "error"}>
              <Text style={{ ...textStyle("sectionTitle", { color: palette().text }) }}>
                {tr("remoteDesktop.connectFailed")}
              </Text>
              <Text
                style={{
                  ...textStyle("body", { color: palette().textSecondary }),
                  textAlign: "center",
                  maxWidth: 460,
                }}
              >
                {remoteDesktopError() ?? tr("error.unsupported")}
              </Text>
              <View style={{ flexDirection: "row", justifyContent: "center", flexWrap: "wrap", gap: space.sm }}>
                <Button label={tr("shell.retryNow")} variant="primary" size="sm" onPress={handleReconnect} />
                <If when={remoteDesktopInputUnavailable() && !remoteDesktopViewOnly()}>
                  <Button
                    testID="remote-desktop-retry-view-only"
                    label={tr("remoteDesktop.viewOnly")}
                    variant="secondary"
                    size="sm"
                    onPress={handleViewOnly}
                  />
                </If>
                <Button label={tr("remoteDesktop.disconnect")} variant="ghost" size="sm" onPress={handleClose} />
              </View>
            </If>
          </View>
        </If>
      </View>
    </View>
  );
}

export function RemoteDesktopOverlay(): JSX.Element {
  return (
    <If when={remoteDesktopOpen() && !remoteDesktopNativeWindowAvailable()}>
      <View
        testID="remote-desktop-overlay"
        accessibilityLabel="remote-desktop-overlay"
        style={{
          position: "absolute",
          top: 0,
          left: 0,
          right: 0,
          bottom: 0,
          zIndex: 90,
          flexDirection: "column",
          backgroundColor: palette().canvas,
        }}
      >
        <RemoteDesktopSurface />
      </View>
    </If>
  );
}

function IncomingSessionRow(props: { session: RemoteDesktopHostSessionInfo }) {
  const pending = signal(false);
  const name = () => props.session.controllerName || tr("device.remoteDesktop");
  const access = () =>
    props.session.viewOnly === true
      ? tr("remoteDesktop.viewOnly")
      : props.session.viewOnly === false
        ? tr("remoteDesktop.controlMode")
        : tr("common.connected");
  async function disconnect() {
    if (pending()) return;
    pending.set(true);
    try {
      await disconnectIncomingHostSession(props.session.sessionId);
    } finally {
      pending.set(false);
    }
  }
  return (
    <View style={{ flexDirection: "row", minWidth: 0, alignItems: "center", gap: space.sm }}>
      <Icon name="monitor" size={14} color={palette().accent} />
      <Text
        style={{
          ...textStyle("caption", { color: palette().text }),
          fontWeight: uiFontWeight("600"),
          minWidth: 0,
          flexShrink: 1,
          numberOfLines: 1,
          textOverflow: "ellipsis",
        }}
      >
        {name()}
      </Text>
      <Badge label={access()} size="xs" />
      <Button
        testID={`remote-desktop-end-${props.session.sessionId}`}
        label={tr("remoteDesktop.disconnect")}
        accessibilityLabel={tr("remoteDesktop.disconnectController", { controller: name() })}
        variant="danger"
        size="sm"
        loading={pending()}
        disabled={pending()}
        onPress={() => void disconnect()}
      />
    </View>
  );
}

export function RemoteDesktopHostBanner(): JSX.Element {
  const expanded = signal(false);
  const multiple = () => remoteDesktopHostSessions().length > 1;
  const width = () => Math.min(layout.inspectorMinWidth, windowSize().width - 2 * space.md);
  effect(() => {
    if (!multiple()) expanded.set(false);
  });
  return (
    <If when={remoteDesktopHostSessions().length > 0}>
      <View
        accessibilityLabel="remote-desktop-host-banner"
        style={{
          position: "absolute",
          top: layout.topBarHeight + space.sm,
          right: space.md,
          zIndex: 80,
          maxWidth: width(),
          gap: space.xs,
          paddingVertical: space.xs,
          paddingHorizontal: space.sm,
          borderRadius: expanded() ? radii.lg : radii.pill,
          backgroundColor: palette().surfaceElevated,
          borderWidth: 1,
          borderColor: palette().border,
          boxShadow: elevationShadow(2),
        }}
      >
        <If
          when={multiple()}
          else={
            <If when={remoteDesktopHostSessions()[0]}>{(session) => <IncomingSessionRow session={session()} />}</If>
          }
        >
          <Button
            testID="remote-desktop-incoming-list"
            size="sm"
            variant="ghost"
            leadingIcon="monitor"
            label={tr("remoteDesktop.incomingCount", { count: formatCount(remoteDesktopHostSessions().length) })}
            trailingIcon={expanded() ? "chevron-up" : "chevron-down"}
            expanded={expanded()}
            onPress={() => expanded.update((value) => !value)}
          />
          <If when={expanded()}>
            <Scroll
              wheelLineHeight={desktopWheelLineHeight()}
              smoothWheel
              scrollbar
              style={{ width: width() - 2 * space.sm, maxHeight: windowSize().height / 2, minHeight: 0 }}
              contentStyle={{ gap: space.xs }}
            >
              <Each of={remoteDesktopHostSessions()} key={(s) => s.sessionId}>
                {(session) => <IncomingSessionRow session={session()} />}
              </Each>
            </Scroll>
          </If>
        </If>
      </View>
    </If>
  );
}
