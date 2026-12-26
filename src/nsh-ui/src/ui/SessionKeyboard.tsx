import { cleanup, context, effect, platform, signal, View, type KeyEvent, type Signal, type ViewProps } from "nsh";
import type { ComposerInputHandle } from "./PromptReferenceEditor";
import { hasEscapeDismiss } from "./overlays";

/** Only the active pane in this window supplies a default typing destination. */
export const SessionTypingTarget = context<Signal<ComposerInputHandle | undefined> | null>(null);

export function SessionKeyboardRoot(props: Pick<ViewProps, "testID" | "accessibilityLabel" | "style" | "children">) {
  const target = signal<ComposerInputHandle>();
  const focused = signal(false);

  // Give the native editor the first keystroke (including IME composition)
  // only when focus has left the entire window's control tree. Never summon
  // a phone's software keyboard just because the conversation is visible.
  effect(() => {
    if (platform.desktop && !focused() && !hasEscapeDismiss()) target()?.focus();
  });

  // A non-editing control can keep keyboard focus after a click or Tab.
  // NSH only bubbles keys that an input didn't use. Leave Space to buttons.
  const pending = new Set<ReturnType<typeof setTimeout>>();
  cleanup(() => pending.forEach(timer => clearTimeout(timer)));
  const resumeTyping = ({ key, modifiers, defaultPrevented, isComposing }: KeyEvent) => {
    const input = target();
    if (!input || hasEscapeDismiss()) return;
    if (defaultPrevented || isComposing || !key.trim() || Array.from(key).length !== 1) return;
    if (modifiers.platform || (!modifiers.altGraph && (modifiers.control || modifiers.alt))) return;
    if (platform.os !== "web") return input.insertText(key);
    // A browser can deliver the same key's default text edit into a field
    // focused during keydown. Finish that event before changing focus.
    const timer = setTimeout(() => {
      pending.delete(timer);
      if (target() === input && !hasEscapeDismiss()) input.insertText(key);
    }, 0);
    pending.add(timer);
  };

  return (
    <SessionTypingTarget.Provider value={target}>
      <View
        testID={props.testID}
        accessibilityLabel={props.accessibilityLabel}
        style={props.style}
        onFocusIn={() => focused.set(true)}
        onFocusOut={() => focused.set(false)}
        onKeyDown={target() ? resumeTyping : undefined}
      >
        {props.children}
      </View>
    </SessionTypingTarget.Provider>
  );
}
