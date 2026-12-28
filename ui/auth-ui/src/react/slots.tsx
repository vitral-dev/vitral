/**
 * Each app binds its own components (a host passes its own `Button` and
 * `Input`). The package never imports a design system. Every slot receives
 * `data-vitral-auth-part` and `className` and must forward both, plus the
 * ARIA and form attributes listed in its props, onto the real element.
 */
import type { FormEvent, ReactNode } from "react";

export interface PartProps {
  "data-vitral-auth-part": string;
  className?: string;
}

export interface FormSlotProps extends PartProps {
  onSubmit: (event: FormEvent<HTMLFormElement>) => void;
  children?: ReactNode;
  "aria-busy"?: boolean;
  "aria-labelledby"?: string;
}

export type ButtonVariant = "primary" | "secondary" | "link";

export interface ButtonSlotProps extends PartProps {
  type: "button" | "submit";
  variant: ButtonVariant;
  disabled?: boolean;
  onClick?: () => void;
  /** What the button acts on, when its text alone does not say (one "Remove" per row). */
  "aria-label"?: string;
  children?: ReactNode;
}

export interface InputSlotProps extends PartProps {
  id: string;
  name: string;
  type: "email" | "password" | "text";
  autoComplete: string;
  inputMode?: "numeric" | "text" | "email";
  pattern?: string;
  minLength?: number;
  maxLength?: number;
  required?: boolean;
  defaultValue?: string;
  disabled?: boolean;
  autoCapitalize?: string;
  spellCheck?: boolean;
  "aria-invalid"?: boolean;
  "aria-describedby"?: string;
}

export interface SelectOption {
  value: string;
  label: string;
}

/** A single choice (the role in the org forms). Forward every prop onto a real `<select>`. */
export interface SelectSlotProps extends PartProps {
  id: string;
  name: string;
  options: readonly SelectOption[];
  defaultValue?: string;
  disabled?: boolean;
  required?: boolean;
  "aria-invalid"?: boolean;
  "aria-describedby"?: string;
}

export interface FieldSlotProps extends PartProps {
  /** The control's id, for `<label htmlFor>`. */
  htmlFor: string;
  label: string;
  /** A hint under the control (the minimum password length). */
  description?: ReactNode;
  descriptionId?: string;
  invalid?: boolean;
  children: ReactNode;
}

export interface AlertSlotProps extends PartProps {
  /** Focus moves here when an error appears: forward `id` and keep it focusable. */
  id: string;
  children: ReactNode;
}

export interface NoticeSlotProps extends PartProps {
  id?: string;
  children: ReactNode;
}

export interface DividerSlotProps extends PartProps {
  children?: ReactNode;
}

export interface AuthUIComponents {
  Form: (props: FormSlotProps) => ReactNode;
  Button: (props: ButtonSlotProps) => ReactNode;
  Input: (props: InputSlotProps) => ReactNode;
  Select: (props: SelectSlotProps) => ReactNode;
  Field: (props: FieldSlotProps) => ReactNode;
  /** `role="alert"`. */
  Alert: (props: AlertSlotProps) => ReactNode;
  /** `role="status"` (polite). */
  Notice: (props: NoticeSlotProps) => ReactNode;
  Divider: (props: DividerSlotProps) => ReactNode;
}

/** Plain semantic HTML. No CSS: style with `classNames` or `[data-vitral-auth-part]`. */
export const htmlAuthUI: AuthUIComponents = {
  Form: ({ onSubmit, children, ...rest }) => (
    <form onSubmit={onSubmit} {...rest}>
      {children}
    </form>
  ),
  Button: ({ variant: _variant, children, ...rest }) => <button {...rest}>{children}</button>,
  Input: (props) => <input {...props} />,
  Select: ({ options, ...rest }) => (
    <select {...rest}>
      {options.map((option) => (
        <option key={option.value} value={option.value}>
          {option.label}
        </option>
      ))}
    </select>
  ),
  Field: ({ htmlFor, label, description, descriptionId, invalid: _invalid, children, ...rest }) => (
    <div {...rest}>
      <label htmlFor={htmlFor}>{label}</label>
      {children}
      {description !== undefined ? <p id={descriptionId}>{description}</p> : null}
    </div>
  ),
  Alert: ({ children, ...rest }) => (
    <div role="alert" aria-live="assertive" tabIndex={-1} {...rest}>
      {children}
    </div>
  ),
  Notice: ({ children, ...rest }) => (
    <div role="status" aria-live="polite" {...rest}>
      {children}
    </div>
  ),
  Divider: ({ children, ...rest }) => (
    <div role="separator" {...rest}>
      {children}
    </div>
  ),
};
