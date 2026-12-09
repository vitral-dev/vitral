/**
 * The console's text at runtime: a provider that merges a partial
 * translation over the English defaults, a hook to read the result, and two
 * small formatters for `{name}` placeholders and `` `code` `` spans.
 */

import { createContext, Fragment, useContext, useMemo, type ReactNode } from "react";
import { en } from "./en";
import type { ConsoleMessages, DeepPartial, PluralMessage } from "./messages";

interface ConsoleText {
  messages: ConsoleMessages;
  /** BCP 47 tag for numbers and times. `undefined`: each page keeps its built-in format. */
  locale: string | undefined;
}

const ConsoleTextContext = createContext<ConsoleText>({ messages: en, locale: undefined });

export interface ConsoleMessagesProviderProps {
  /** Overrides for any part of the catalog. Missing entries fall back to the enclosing provider, then English. */
  messages?: DeepPartial<ConsoleMessages>;
  /** Locale for numbers and times. Missing: the enclosing provider's, else today's formats. */
  locale?: string;
  children?: ReactNode;
}

export function ConsoleMessagesProvider({ messages, locale, children }: ConsoleMessagesProviderProps) {
  const parent = useContext(ConsoleTextContext);
  const value = useMemo<ConsoleText>(
    () => ({
      messages: messages ? mergeMessages(parent.messages, messages) : parent.messages,
      locale: locale ?? parent.locale,
    }),
    [parent, messages, locale],
  );
  return <ConsoleTextContext.Provider value={value}>{children}</ConsoleTextContext.Provider>;
}

/** The merged catalog: English, then every enclosing provider's overrides. */
export function useConsoleMessages(): ConsoleMessages {
  return useContext(ConsoleTextContext).messages;
}

/** The locale given to the nearest provider, or `undefined`. */
export function useConsoleLocale(): string | undefined {
  return useContext(ConsoleTextContext).locale;
}

/**
 * A page's `messages` option: overrides one section for that page only, on
 * top of whatever the providers above it set.
 */
export function SectionMessages<K extends keyof ConsoleMessages>({
  section,
  messages,
  children,
}: {
  section: K;
  messages: DeepPartial<ConsoleMessages[K]> | undefined;
  children?: ReactNode;
}) {
  const parent = useContext(ConsoleTextContext);
  const value = useMemo<ConsoleText>(() => {
    if (!messages) return parent;
    const override = { [section]: messages } as DeepPartial<ConsoleMessages>;
    return { messages: mergeMessages(parent.messages, override), locale: parent.locale };
  }, [parent, section, messages]);
  return <ConsoleTextContext.Provider value={value}>{children}</ConsoleTextContext.Provider>;
}

/** `base` with every string in `override` put in its place. Entries that are `undefined` or not strings/objects are ignored. */
export function mergeMessages<T>(base: T, override: DeepPartial<T> | undefined): T {
  return mergeRecords(base, override) as T;
}

function mergeRecords(base: unknown, override: unknown): unknown {
  if (!isRecord(base) || !isRecord(override)) return base;
  const out: Record<string, unknown> = { ...base };
  for (const [key, value] of Object.entries(override)) {
    if (key === "__proto__") continue;
    if (typeof value === "string") out[key] = value;
    else if (isRecord(value)) out[key] = mergeRecords(isRecord(out[key]) ? out[key] : {}, value);
  }
  return out;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const PLACEHOLDER = /\{(\w+)\}/g;

/** Fill `{name}` placeholders. A placeholder without a value is left as written. */
export function format(template: string, values: Record<string, string | number> = {}): string {
  return template.replace(PLACEHOLDER, (whole, name: string) =>
    Object.prototype.hasOwnProperty.call(values, name) ? String(values[name]) : whole,
  );
}

/**
 * Like `format`, for text shown in the page: values may be elements, and
 * text between backticks becomes `<code>`. Use `format` for attributes.
 */
export function rich(template: string, values: Record<string, ReactNode> = {}): ReactNode {
  const parts = template.split("`");
  const out: ReactNode[] = [];
  parts.forEach((part, index) => {
    const isCode = index % 2 === 1;
    if (isCode && index === parts.length - 1) {
      // An unpaired backtick stays plain text.
      out.push(...fill(`\`${part}`, values, `t${index}`));
    } else if (isCode) {
      out.push(
        <code key={`c${index}`}>
          {fill(part, values, `c${index}`)}
        </code>,
      );
    } else {
      out.push(...fill(part, values, `t${index}`));
    }
  });
  return out.length === 1 ? out[0] : out;
}

function fill(text: string, values: Record<string, ReactNode>, keyPrefix: string): ReactNode[] {
  const pieces = text.split(PLACEHOLDER);
  const out: ReactNode[] = [];
  pieces.forEach((piece, index) => {
    if (index % 2 === 0) {
      if (piece !== "") out.push(piece);
    } else if (Object.prototype.hasOwnProperty.call(values, piece)) {
      out.push(<Fragment key={`${keyPrefix}-${index}`}>{values[piece]}</Fragment>);
    } else {
      out.push(`{${piece}}`);
    }
  });
  return out;
}

/** `one` for exactly 1, else `other`, with `{count}` filled in. */
export function plural(count: number, message: PluralMessage, values: Record<string, string | number> = {}): string {
  return format(count === 1 ? message.one : message.other, { count, ...values });
}
