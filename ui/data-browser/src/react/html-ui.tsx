/**
 * Reference slots built from semantic elements. Apps replace this with shadcn.
 * Classes are styled in styles.css with semantic variables only.
 */

import { useEffect, useId, useRef } from "react";
import type {
  BadgeSlotProps,
  ButtonSlotProps,
  CheckboxSlotProps,
  DataBrowserUI,
  DialogSlotProps,
  DropdownMenuSlotProps,
  InputSlotProps,
  KbdSlotProps,
  ModeSwitchSlotProps,
  PanelSlotProps,
  PopoverSlotProps,
  SelectSlotProps,
  SheetSlotProps,
  SkeletonSlotProps,
  TextareaSlotProps,
  TooltipSlotProps,
  TraySlotProps,
} from "./slots";

function Button({ children, onClick, type = "button", variant = "default", disabled, title, ...aria }: ButtonSlotProps) {
  return (
    <button type={type} className={`vdb-button vdb-button-${variant}`} onClick={onClick} disabled={disabled} title={title} {...aria}>
      {children}
    </button>
  );
}

function Input({ id, value, onChange, placeholder, type = "text", disabled, autoFocus, onBlur, onKeyDown, ...aria }: InputSlotProps) {
  return (
    <input
      id={id}
      className="vdb-input"
      value={value}
      placeholder={placeholder}
      type={type}
      disabled={disabled}
      autoFocus={autoFocus}
      onBlur={onBlur}
      onKeyDown={onKeyDown}
      onChange={(event) => onChange(event.target.value)}
      {...aria}
    />
  );
}

function Select({ value, onChange, options, disabled, ...aria }: SelectSlotProps) {
  return (
    <select className="vdb-input" value={value} disabled={disabled} onChange={(event) => onChange(event.target.value)} {...aria}>
      {options.map((option) => (
        <option key={option.value} value={option.value} disabled={option.disabled}>
          {option.label}
        </option>
      ))}
    </select>
  );
}

function Popover({ open, trigger, children, label }: PopoverSlotProps) {
  return (
    <div className="vdb-popover">
      {trigger}
      {open ? (
        <div role="dialog" aria-label={label} className="vdb-popover-panel">
          {children}
        </div>
      ) : null}
    </div>
  );
}

function Sheet({ open, onOpenChange, title, children }: SheetSlotProps) {
  if (!open) return null;
  return (
    <div role="dialog" aria-modal="true" aria-label={title} className="vdb-sheet">
      <button type="button" className="vdb-button vdb-button-ghost" onClick={() => onOpenChange(false)}>
        {title}
      </button>
      {children}
    </div>
  );
}

function Panel({ title, children }: PanelSlotProps) {
  return (
    <section className="vdb-panel" aria-label={title}>
      {children}
    </section>
  );
}

function Badge({ children, variant = "default" }: BadgeSlotProps) {
  return <span className={`vdb-badge vdb-badge-${variant}`}>{children}</span>;
}

function Tooltip({ content, children }: TooltipSlotProps) {
  return (
    <span className="vdb-tooltip-wrap">
      {children}
      <span role="tooltip" className="vdb-tooltip">
        {content}
      </span>
    </span>
  );
}

function Skeleton(_props: SkeletonSlotProps) {
  return <span data-slot="skeleton" className="vdb-skeleton" />;
}

function DropdownMenu({ trigger, items, label }: DropdownMenuSlotProps) {
  return (
    <details className="vdb-menu">
      <summary aria-label={label} className="vdb-menu-summary">
        {trigger}
      </summary>
      <div role="menu" aria-label={label} className="vdb-menu-list">
        {items.map((item) => (
          <button key={item.id} type="button" role="menuitem" className="vdb-button vdb-button-ghost" disabled={item.disabled} onClick={item.onSelect}>
            {item.label}
          </button>
        ))}
      </div>
    </details>
  );
}

function Kbd({ children }: KbdSlotProps) {
  return <kbd className="vdb-kbd">{children}</kbd>;
}

function Tray({ children }: TraySlotProps) {
  return <div className="vdb-tray-slot">{children}</div>;
}

function ModeSwitch({ mode, onChange, viewLabel, editLabel, label }: ModeSwitchSlotProps) {
  return (
    <div role="group" aria-label={label} className="vdb-mode" data-mode={mode}>
      <button type="button" className="vdb-button vdb-button-ghost" aria-pressed={mode === "view"} onClick={() => onChange("view")}>
        {viewLabel}
      </button>
      <button type="button" className="vdb-button vdb-button-ghost" aria-pressed={mode === "edit"} onClick={() => onChange("edit")}>
        {editLabel}
      </button>
    </div>
  );
}

const FOCUSABLE = "button, [href], input, select, textarea, [tabindex]:not([tabindex='-1'])";

function focusable(root: HTMLElement): HTMLElement[] {
  return [...root.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((element) => !element.hasAttribute("disabled"));
}

function Dialog({ open, onOpenChange, title, children, onConfirm }: DialogSlotProps) {
  const ref = useRef<HTMLDivElement>(null);
  const titleId = useId();
  const onClose = useRef(onOpenChange);
  const onYes = useRef(onConfirm);
  onClose.current = onOpenChange;
  onYes.current = onConfirm;

  useEffect(() => {
    if (!open) return;
    const root = ref.current;
    if (!root) return;
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const items = focusable(root);
    (items[0] ?? root).focus();
    function onKey(event: KeyboardEvent) {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        onClose.current(false);
        return;
      }
      if ((event.metaKey || event.ctrlKey) && event.key === "Enter") {
        event.preventDefault();
        event.stopPropagation();
        onYes.current?.();
        return;
      }
      if (event.key !== "Tab") return;
      const list = focusable(root!);
      if (list.length === 0) {
        event.preventDefault();
        return;
      }
      const first = list[0]!;
      const last = list[list.length - 1]!;
      const active = document.activeElement;
      if (event.shiftKey && (active === first || active === root)) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && active === last) {
        event.preventDefault();
        first.focus();
      }
    }
    root.addEventListener("keydown", onKey);
    return () => {
      root.removeEventListener("keydown", onKey);
      previous?.focus();
    };
  }, [open]);

  if (!open) return null;
  return (
    <div className="vdb-dialog-backdrop">
      <div ref={ref} role="dialog" aria-modal="true" aria-labelledby={titleId} tabIndex={-1} className="vdb-dialog">
        <h2 id={titleId}>{title}</h2>
        {children}
      </div>
    </div>
  );
}

function Textarea({ id, value, onChange, placeholder, disabled, rows = 8, onBlur, ...aria }: TextareaSlotProps) {
  return (
    <textarea
      id={id}
      className="vdb-textarea"
      value={value}
      placeholder={placeholder}
      disabled={disabled}
      rows={rows}
      onBlur={onBlur}
      onChange={(event) => onChange(event.target.value)}
      {...aria}
    />
  );
}

function Checkbox({ id, checked, onChange, disabled, ...aria }: CheckboxSlotProps) {
  return (
    <input
      id={id}
      type="checkbox"
      className="vdb-checkbox"
      checked={checked}
      disabled={disabled}
      onChange={(event) => onChange(event.target.checked)}
      {...aria}
    />
  );
}

export const htmlDataBrowserUI: DataBrowserUI = {
  Button,
  Input,
  Select,
  Popover,
  Sheet,
  Panel,
  Badge,
  Tooltip,
  Skeleton,
  DropdownMenu,
  Kbd,
  Tray,
  ModeSwitch,
  Dialog,
  Textarea,
  Checkbox,
};

