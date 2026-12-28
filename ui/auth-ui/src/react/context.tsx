import { createContext, useContext, useMemo, type ReactNode } from "react";
import type { AuthClient } from "../core/client";
import type { AuthError } from "../core/errors";
import { createTranslator, errorMessage, type Messages, type Translate } from "../core/i18n";
import { htmlAuthUI, type AuthUIComponents } from "./slots";

export const FORM_NAMES = [
  "sign-in",
  "sign-up",
  "verify-email",
  "reset-request",
  "reset",
  "email-sign-in",
  "magic-link",
  "two-factor",
  "oauth",
  "oauth-callback",
  "sign-out",
  "account",
  "change-password",
  "sessions",
  "totp",
  "passkeys",
  "step-up",
  "orgs-create",
  "orgs-invite",
  "orgs-role",
  "orgs-invitation",
  "orgs-members",
  "orgs-invitations",
  "orgs-leave",
] as const;

export type FormName = (typeof FORM_NAMES)[number];

export const PART_ELEMENTS = [
  "section",
  "form",
  "title",
  "description",
  "field",
  "input",
  "select",
  "submit",
  "button",
  "alert",
  "notice",
  "divider",
  "list",
  "item",
  "term",
  "detail",
  "code",
] as const;

export type PartElement = (typeof PART_ELEMENTS)[number];

/** `sign-in.input`, `two-factor.submit`, … */
export type AuthUIPart = `${FormName}.${PartElement}`;

/**
 * Classes per part. A bare element (`input`) applies to every form; a full
 * part (`sign-in.input`) to one. Both are added when both are set.
 */
export type AuthUIClassNames = Partial<Record<AuthUIPart | PartElement, string>>;

/** The two looks Anthropic allows for the Claude button. */
export type ClaudeButtonTheme = "light" | "dark";

export type RenderError = (error: AuthError, t: Translate) => ReactNode;

export interface AuthUIContextValue {
  client: AuthClient | null;
  t: Translate;
  locale: string;
  components: AuthUIComponents;
  classNames: AuthUIClassNames;
  claudeButtonTheme: ClaudeButtonTheme;
  renderError: RenderError;
}

const defaultRenderError: RenderError = (error, t) => errorMessage(error, t);

const DEFAULT_CONTEXT: AuthUIContextValue = {
  client: null,
  t: createTranslator({ locale: "en" }),
  locale: "en",
  components: htmlAuthUI,
  classNames: {},
  claudeButtonTheme: "light",
  renderError: defaultRenderError,
};

const AuthUIContext = createContext<AuthUIContextValue>(DEFAULT_CONTEXT);

export interface AuthUIProviderProps {
  client: AuthClient;
  /** `es`, `es-MX`, `en`… Default `en`. */
  locale?: string;
  /** Overrides per locale or language, merged key by key over the bundled catalogs. */
  messages?: Partial<Record<string, Messages>>;
  components?: Partial<AuthUIComponents>;
  classNames?: AuthUIClassNames;
  /** The Claude button, light or dark. Pass the theme of the page: nothing is detected. Default `light`. */
  claudeButtonTheme?: ClaudeButtonTheme;
  /** How an error is shown. The default is the catalog text and never shows `detail`. */
  renderError?: RenderError;
  children?: ReactNode;
}

export function AuthUIProvider(p: AuthUIProviderProps) {
  const locale = p.locale ?? "en";
  const { client, messages, components, classNames, claudeButtonTheme, renderError } = p;
  const value = useMemo<AuthUIContextValue>(
    () => ({
      client,
      t: createTranslator({ locale, messages }),
      locale,
      components: components ? { ...htmlAuthUI, ...components } : htmlAuthUI,
      classNames: classNames ?? {},
      claudeButtonTheme: claudeButtonTheme ?? "light",
      renderError: renderError ?? defaultRenderError,
    }),
    [client, locale, messages, components, classNames, claudeButtonTheme, renderError],
  );
  return <AuthUIContext.Provider value={value}>{p.children}</AuthUIContext.Provider>;
}

export function useAuthUIContext(): AuthUIContextValue {
  return useContext(AuthUIContext);
}

/** The provider's client unless the form got its own. */
export function useAuthClient(override?: AuthClient): AuthClient {
  const { client } = useAuthUIContext();
  const chosen = override ?? client;
  if (!chosen) throw new Error("auth-ui: pass `client` to the form or render it inside <AuthUIProvider client>");
  return chosen;
}

export function joinClasses(...parts: (string | undefined | null | false)[]): string | undefined {
  const out = parts.filter((p): p is string => typeof p === "string" && p !== "").join(" ");
  return out === "" ? undefined : out;
}
