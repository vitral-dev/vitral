// Shared machinery of the forms: one submit at a time, password fields cleared after every
// settle, the error alert with focus, field ARIA, heading focus on a step change.
import { useCallback, useEffect, useId, useRef, useState, type ReactNode } from "react";
import type { AuthClient, AuthResult } from "../core/client";
import { FIELD_OF_ERROR, authError, type AuthError, type AuthErrorCode } from "../core/errors";
import {
  joinClasses,
  useAuthClient,
  useAuthUIContext,
  type AuthUIContextValue,
  type FormName,
  type PartElement,
} from "./context";
import type { InputSlotProps, PartProps } from "./slots";

export interface BaseFormProps {
  /** Overrides the provider's client for this form. */
  client?: AuthClient;
  className?: string;
  onError?: (error: AuthError) => void;
}

export type FieldName = "email" | "password" | "currentPassword" | "newPassword" | "confirmPassword" | "name" | "code" | "backupCode";

/** Which field an error code points at, in this form. */
function fieldFor(code: AuthErrorCode, passwordField: FieldName, codeField: FieldName): FieldName | null {
  const field = FIELD_OF_ERROR[code];
  if (field === "password") return passwordField;
  if (field === "code") return codeField;
  return field ?? null;
}

export function clearPasswords(form: HTMLFormElement | null): void {
  if (!form) return;
  for (const input of Array.from(form.querySelectorAll<HTMLInputElement>('input[type="password"]'))) input.value = "";
}

export function readField(form: HTMLFormElement, name: string): string {
  const value = new FormData(form).get(name);
  return typeof value === "string" ? value : "";
}

export interface RunOptions {
  /** Returns true when it dealt with the error: it is then neither shown nor reported. */
  intercept?: (error: AuthError) => boolean;
}

/** What a screen needs whatever client it talks to. */
export interface ActionKit {
  ui: AuthUIContextValue;
  pending: boolean;
  error: AuthError | null;
  part(element: PartElement, extra?: string): PartProps;
  /** Runs one call. A second submit while one is in flight is ignored. */
  run<T>(form: HTMLFormElement | null, call: () => Promise<AuthResult<T>>, onOk: (value: T) => void, o?: RunOptions): Promise<void>;
  /** A local check failed: show it like a backend error, without a request. */
  reject(code: AuthErrorCode, form?: HTMLFormElement | null): void;
  clearError(): void;
  alertId: string;
  /** Props for an input: id, name, ARIA. */
  input(name: FieldName, extra: Omit<InputSlotProps, "id" | "name" | "data-vitral-auth-part"> & { hintId?: string }): InputSlotProps;
  inputId(name: FieldName): string;
  alert: ReactNode;
}

export interface FormKit extends ActionKit {
  client: AuthClient;
}

interface KitFields {
  passwordField?: FieldName;
  codeField?: FieldName;
}

export function useFormKit(form: FormName, props: BaseFormProps, o: KitFields = {}): FormKit {
  const client = useAuthClient(props.client);
  return { ...useActionKit(form, props, o), client };
}

export function useActionKit(form: FormName, props: { onError?: (error: AuthError) => void }, o: KitFields = {}): ActionKit {
  const ui = useAuthUIContext();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<AuthError | null>(null);
  const busy = useRef(false);
  const mounted = useRef(true);
  const baseId = useId();
  const alertId = `${baseId}-alert`;
  const onError = props.onError;

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  useEffect(() => {
    if (!error) return;
    const el = typeof document === "undefined" ? null : document.getElementById(alertId);
    el?.focus();
  }, [error, alertId]);

  const part = useCallback(
    (element: PartElement, extra?: string): PartProps => {
      const name = `${form}.${element}` as const;
      return {
        "data-vitral-auth-part": name,
        className: joinClasses(ui.classNames[element], ui.classNames[name], extra),
      };
    },
    [form, ui.classNames],
  );

  const showError = useCallback(
    (err: AuthError) => {
      if (mounted.current) setError(err);
      onError?.(err);
    },
    [onError],
  );

  const run = useCallback(
    async <T,>(formEl: HTMLFormElement | null, call: () => Promise<AuthResult<T>>, onOk: (value: T) => void, opts?: RunOptions) => {
      if (busy.current) return;
      busy.current = true;
      setPending(true);
      setError(null);
      let result: AuthResult<T>;
      try {
        result = await call();
      } catch {
        // Adapters never reject; an app override might.
        result = { ok: false, error: authError("unknown", { detail: "adapter rejected" }) };
      } finally {
        clearPasswords(formEl);
        busy.current = false;
        if (mounted.current) setPending(false);
      }
      if (result.ok) onOk(result.value);
      else if (!opts?.intercept?.(result.error)) showError(result.error);
    },
    [showError],
  );

  const reject = useCallback(
    (code: AuthErrorCode, formEl?: HTMLFormElement | null) => {
      clearPasswords(formEl ?? null);
      showError(authError(code, { detail: "local check" }));
    },
    [showError],
  );

  const passwordField = o.passwordField ?? "password";
  const invalidField = error ? fieldFor(error.code, passwordField, o.codeField ?? "code") : null;

  const inputId = (name: FieldName) => `${baseId}-${name}`;
  const input: ActionKit["input"] = (name, extra) => {
    const { hintId, className, ...rest } = extra;
    const invalid = invalidField === name;
    const describedBy = joinClasses(hintId, invalid ? alertId : undefined);
    const out: InputSlotProps = {
      ...rest,
      ...part("input", className),
      id: inputId(name),
      name,
    };
    if (invalid) out["aria-invalid"] = true;
    if (describedBy) out["aria-describedby"] = describedBy;
    return out;
  };

  const { Alert } = ui.components;
  const alert = error ? (
    <Alert id={alertId} {...part("alert")}>
      {ui.renderError(error, ui.t)}
    </Alert>
  ) : null;

  return {
    ui,
    pending,
    error,
    part,
    run,
    reject,
    clearError: () => setError(null),
    alertId,
    input,
    inputId,
    alert,
  };
}

/** Focus the heading of a step that replaced another one. */
export function useHeadingFocus(enabled: boolean | undefined): { id: string } {
  const id = `${useId()}-title`;
  useEffect(() => {
    if (!enabled || typeof document === "undefined") return;
    document.getElementById(id)?.focus();
  }, [enabled, id]);
  return { id };
}

export const EMAIL_SHAPE = /^[^\s@]+@[^\s@]+$/;

export function digitsPattern(length: number): string {
  return `\\d{${length}}`;
}

export function isDigits(value: string, length: number): boolean {
  return value.length === length && /^\d+$/.test(value);
}
