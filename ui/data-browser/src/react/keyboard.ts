/** Shortcuts from the v2 layout, including the write keys used in Edit. */

export const SHORTCUTS: readonly { keys: string; message: string }[] = [
  { keys: "↑ ↓ ← →", message: "keyboard.arrows" },
  { keys: "Enter", message: "keyboard.enter" },
  { keys: "Esc", message: "keyboard.escape" },
  { keys: "/", message: "keyboard.slash" },
  { keys: "[ ]", message: "keyboard.brackets" },
  { keys: "r", message: "keyboard.refresh" },
  { keys: "i", message: "keyboard.inspector" },
  { keys: "⌘K", message: "keyboard.palette" },
  { keys: "⌘C", message: "keyboard.copyCell" },
  { keys: "⇧⌘C", message: "keyboard.copyRow" },
  { keys: "?", message: "keyboard.helpKey" },
  { keys: "F2", message: "keyboard.f2" },
  { keys: "n", message: "keyboard.newDocument" },
  { keys: "⌘D", message: "keyboard.duplicate" },
  { keys: "⌘⌫", message: "keyboard.deleteSelection" },
  { keys: "⌘Z", message: "keyboard.undo" },
  { keys: "⇧⌘Z", message: "keyboard.redo" },
  { keys: "⌘↵", message: "keyboard.apply" },
  { keys: "⇧⌘E", message: "keyboard.modeSwitch" },
];

export function isTypingTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (target.isContentEditable) return true;
  const tag = target.tagName;
  return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT";
}
