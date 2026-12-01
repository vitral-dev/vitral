/**
 * Catalog lookup with `{name}` interpolation. No ICU: no plurals, no
 * selectors. A missing key gives the key back; a missing variable leaves
 * `{name}` in the text.
 */
import en from "../../messages/en.json";
import es from "../../messages/es.json";
import type { AuthError } from "./errors";

export type Messages = { [key: string]: string | Messages };

export type TranslateVars = Readonly<Record<string, string | number>>;

export interface Translate {
  (key: string, vars?: TranslateVars): string;
  /** The language the bundled catalog came from (`en` or `es`). */
  readonly language: string;
}

export const BUNDLED_MESSAGES: Readonly<Record<string, Messages>> = Object.freeze({ en: en as Messages, es: es as Messages });

export const DEFAULT_LOCALE = "en";

function own(obj: object, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(obj, key);
}

function lookup(messages: Messages | undefined, key: string): string | undefined {
  let current: string | Messages | undefined = messages;
  for (const part of key.split(".")) {
    if (typeof current !== "object" || current === null || !own(current, part)) return undefined;
    current = current[part];
  }
  return typeof current === "string" ? current : undefined;
}

export function interpolate(template: string, vars?: TranslateVars): string {
  if (!vars) return template;
  return template.replace(/\{([A-Za-z0-9_]+)\}/g, (match, name: string) => (own(vars, name) ? String(vars[name]) : match));
}

/** Key by key: an override replaces one string and keeps its siblings. */
export function mergeMessages(base: Messages, override: Messages | undefined): Messages {
  if (!override) return base;
  const out: Messages = { ...base };
  for (const key of Object.keys(override)) {
    const next = override[key];
    const prev = out[key];
    if (typeof next === "object" && next !== null && typeof prev === "object" && prev !== null) {
      out[key] = mergeMessages(prev, next);
    } else if (next !== undefined) {
      out[key] = next;
    }
  }
  return out;
}

function languageOf(locale: string): string {
  return locale.toLowerCase().split(/[-_]/)[0] ?? "";
}

/**
 * Lookup order: overrides for the exact locale, overrides for its language
 * (`es-MX` → `es`), the bundled catalog for that language, bundled `en`,
 * then the key itself.
 */
export function createTranslator(o: { locale?: string; messages?: Partial<Record<string, Messages>> } = {}): Translate {
  const locale = o.locale && o.locale.trim() !== "" ? o.locale : DEFAULT_LOCALE;
  const language = languageOf(locale);
  const overrides = o.messages ?? {};
  const bundledLanguage = own(BUNDLED_MESSAGES, language) ? language : DEFAULT_LOCALE;
  const chain: (Messages | undefined)[] = [];
  if (own(overrides, locale)) chain.push(overrides[locale]);
  if (language !== locale && own(overrides, language)) chain.push(overrides[language]);
  chain.push(BUNDLED_MESSAGES[bundledLanguage]);
  if (bundledLanguage !== DEFAULT_LOCALE) chain.push(BUNDLED_MESSAGES[DEFAULT_LOCALE]);
  const translate = (key: string, vars?: TranslateVars): string => {
    for (const messages of chain) {
      const found = lookup(messages, key);
      if (found !== undefined) return interpolate(found, vars);
    }
    return key;
  };
  return Object.assign(translate, { language: bundledLanguage });
}

/** The default text for an error. `detail` is never part of it. */
export function errorMessage(err: AuthError, t: Translate): string {
  if (err.code === "rate_limited" && typeof err.retryAfterSeconds === "number") {
    return t("errors.rate_limited_retry", { seconds: err.retryAfterSeconds });
  }
  const key = `errors.${err.code}`;
  const text = t(key);
  return text === key ? t("errors.unknown") : text;
}
