/**
 * Tiny interpolation. `{name}` is replaced. There is no ICU: no plurals,
 * no selectors. A missing key returns the key. A missing variable leaves
 * `{name}` in the string.
 */

import type { FilterOp } from "./contract";

export type Messages = { [key: string]: string | Messages };

/** Message key for a filter op. `starts_with` is `filter.ops.startsWith`. */
export const FILTER_OP_KEY: { [K in FilterOp]: string } = {
  eq: "filter.ops.eq",
  neq: "filter.ops.neq",
  gt: "filter.ops.gt",
  gte: "filter.ops.gte",
  lt: "filter.ops.lt",
  lte: "filter.ops.lte",
  in: "filter.ops.in",
  contains: "filter.ops.contains",
  starts_with: "filter.ops.startsWith",
  is_null: "filter.ops.isNull",
  not_null: "filter.ops.notNull",
  is_true: "filter.ops.isTrue",
  is_false: "filter.ops.isFalse",
};

export function t(messages: Messages, key: string, vars?: Record<string, string | number>): string {
  const template = lookup(messages, key);
  if (template === undefined) return key;
  if (!vars) return template;
  return template.replace(/\{([A-Za-z0-9_]+)\}/g, (match, name: string) => {
    if (!Object.prototype.hasOwnProperty.call(vars, name)) return match;
    return String(vars[name]);
  });
}

export function hasMessage(messages: Messages, key: string): boolean {
  return lookup(messages, key) !== undefined;
}

function lookup(messages: Messages, key: string): string | undefined {
  let current: string | Messages = messages;
  for (const part of key.split(".")) {
    if (typeof current !== "object" || current === null || !Object.prototype.hasOwnProperty.call(current, part)) {
      return undefined;
    }
    const next: string | Messages | undefined = current[part];
    if (next === undefined) return undefined;
    current = next;
  }
  return typeof current === "string" ? current : undefined;
}
