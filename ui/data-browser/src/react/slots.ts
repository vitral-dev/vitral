/**
 * Each app binds its own components. The console passes its theme. The OSS
 * dashboard passes upstream shadcn. The package never imports either.
 *
 * Badge variants `environment` and `mode` are how the app colors the
 * production chip and the view/edit chip. This package only picks the variant.
 *
 * `Tray` is the change tray container. The console wraps it in its glass
 * style. OSS uses the card color. It stays empty until there is a pending
 * change or a session undo.
 * `ModeSwitch` is rendered only when a write adapter is passed and the
 * capabilities model says the view/edit switch may appear.
 * `Dialog` is the review, conflict, and leave confirmation. It traps focus.
 * `Textarea` is Edit as JSON. `Checkbox` is a boolean cell.
 */

import type { ReactNode } from "react";

export type BadgeVariant = "default" | "secondary" | "outline" | "destructive" | "environment" | "mode";

export type ButtonVariant = "default" | "ghost" | "outline" | "destructive";

export interface ButtonSlotProps {
  children?: ReactNode;
  onClick?: () => void;
  type?: "button" | "submit";
  variant?: ButtonVariant;
  disabled?: boolean;
  title?: string;
  "aria-label"?: string;
  "aria-pressed"?: boolean;
  "aria-expanded"?: boolean;
  "aria-selected"?: boolean;
  "aria-current"?: boolean | "page";
  /** Inspector Fields/JSON. The slot must forward this onto the button. */
  role?: "tab";
}

export interface InputSlotProps {
  id?: string;
  value: string;
  onChange: (value: string) => void;
  placeholder?: string;
  "aria-label": string;
  type?: "text" | "search";
  disabled?: boolean;
  autoFocus?: boolean;
  onBlur?: () => void;
  onKeyDown?: (event: { key: string; metaKey: boolean; ctrlKey: boolean; shiftKey: boolean; preventDefault: () => void; stopPropagation: () => void }) => void;
}

export interface SelectOption {
  value: string;
  label: string;
  disabled?: boolean;
}

export interface SelectSlotProps {
  value: string;
  onChange: (value: string) => void;
  options: readonly SelectOption[];
  "aria-label": string;
  disabled?: boolean;
}

export interface PopoverSlotProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  trigger: ReactNode;
  children: ReactNode;
  label: string;
}

export interface SheetSlotProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  children: ReactNode;
}

export interface PanelSlotProps {
  title: string;
  children: ReactNode;
}

export interface BadgeSlotProps {
  children: ReactNode;
  variant?: BadgeVariant;
}

export interface TooltipSlotProps {
  content: ReactNode;
  children: ReactNode;
}

export interface SkeletonSlotProps {
  "aria-hidden"?: boolean;
}

export interface DropdownItem {
  id: string;
  label: string;
  onSelect: () => void;
  disabled?: boolean;
}

export interface DropdownMenuSlotProps {
  trigger: ReactNode;
  items: readonly DropdownItem[];
  label: string;
}

export interface KbdSlotProps {
  children: ReactNode;
}

export interface TraySlotProps {
  children?: ReactNode;
}

export interface ModeSwitchSlotProps {
  mode: "view" | "edit";
  onChange: (mode: "view" | "edit") => void;
  viewLabel: string;
  editLabel: string;
  /** Accessible name for the view/edit group. */
  label: string;
}

export interface DialogSlotProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  children: ReactNode;
  /** ⌘Enter or Ctrl+Enter while the dialog is open. */
  onConfirm?: () => void;
}

export interface TextareaSlotProps {
  id?: string;
  value: string;
  onChange: (value: string) => void;
  placeholder?: string;
  disabled?: boolean;
  rows?: number;
  "aria-label": string;
  "aria-invalid"?: boolean;
  "aria-describedby"?: string;
  onBlur?: () => void;
}

export interface CheckboxSlotProps {
  id?: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
  disabled?: boolean;
  "aria-label": string;
}

export interface DataBrowserUI {
  Button: (props: ButtonSlotProps) => ReactNode;
  Input: (props: InputSlotProps) => ReactNode;
  Select: (props: SelectSlotProps) => ReactNode;
  Popover: (props: PopoverSlotProps) => ReactNode;
  /** Narrow viewport. The docked inspector uses {@link DataBrowserUI.Panel}. */
  Sheet: (props: SheetSlotProps) => ReactNode;
  /** Docked inspector container. Not a modal. */
  Panel: (props: PanelSlotProps) => ReactNode;
  Badge: (props: BadgeSlotProps) => ReactNode;
  Tooltip: (props: TooltipSlotProps) => ReactNode;
  Skeleton: (props: SkeletonSlotProps) => ReactNode;
  DropdownMenu: (props: DropdownMenuSlotProps) => ReactNode;
  Kbd: (props: KbdSlotProps) => ReactNode;
  /** Change tray container. Empty until a write is pending or can be undone. */
  Tray: (props: TraySlotProps) => ReactNode;
  /**
   * View / Edit. Rendered only when a write adapter is set and
   * `deriveCapabilities` reports `modeAvailable`.
   */
  ModeSwitch?: (props: ModeSwitchSlotProps) => ReactNode;
  /** Review, conflict, and leave dialogs. Focus is trapped while open. */
  Dialog?: (props: DialogSlotProps) => ReactNode;
  /** Edit as JSON. A plain textarea. No editor dependency. */
  Textarea?: (props: TextareaSlotProps) => ReactNode;
  /** Boolean cells and fields. */
  Checkbox?: (props: CheckboxSlotProps) => ReactNode;
}
