// A destructive button that asks first, in place: no dialog and no `window.confirm`.
import { useEffect, useId, useRef, useState } from "react";
import type { AuthUIContextValue, PartElement } from "./context";
import type { PartProps } from "./slots";

export interface InlineConfirmProps {
  /** The kit of the screen (its texts, slots, part names and whether a call is running). */
  kit: { ui: AuthUIContextValue; pending: boolean; part(element: PartElement): PartProps };
  label: string;
  /** What the button acts on, when several share `label`. */
  ariaLabel?: string;
  /** Says what will happen. It takes the focus and names the group. */
  question: string;
  /** The button that does it. Default: `label`. */
  confirmLabel?: string;
  /** Default "Cancel". */
  cancelLabel?: string;
  onConfirm: () => void;
}

export function InlineConfirm(p: InlineConfirmProps) {
  const [asking, setAsking] = useState(false);
  const { ui, pending, part } = p.kit;
  const { Button } = ui.components;
  const questionId = useId();
  const root = useRef<HTMLSpanElement>(null);
  const moved = useRef(false);

  useEffect(() => {
    // Not on the first render: only when the user opened or closed the question.
    if (!moved.current) return;
    moved.current = false;
    if (asking) document.getElementById(questionId)?.focus();
    else root.current?.querySelector("button")?.focus();
  }, [asking, questionId]);

  const show = (next: boolean) => {
    moved.current = true;
    setAsking(next);
  };
  return (
    <span ref={root} role={asking ? "group" : undefined} aria-labelledby={asking ? questionId : undefined}>
      {asking ? (
        <>
          <span id={questionId} tabIndex={-1} {...part("description")}>
            {p.question}
          </span>
          <Button
            type="button"
            variant="primary"
            disabled={pending}
            onClick={() => {
              setAsking(false);
              p.onConfirm();
            }}
            {...part("button")}
          >
            {p.confirmLabel ?? p.label}
          </Button>
          <Button type="button" variant="secondary" disabled={pending} onClick={() => show(false)} {...part("button")}>
            {p.cancelLabel ?? ui.t("common.cancel")}
          </Button>
        </>
      ) : (
        <Button type="button" variant="secondary" disabled={pending} aria-label={p.ariaLabel} onClick={() => show(true)} {...part("button")}>
          {p.label}
        </Button>
      )}
    </span>
  );
}
