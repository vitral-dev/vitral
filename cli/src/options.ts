// A component's installation options (`orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })`):
// checked here before anything is sent, with the rules the engine applies to a unit's `options`.
//
// They are plain JSON data: objects, arrays, strings, booleans, `null` and integers. They travel
// twice: in the deploy body as the unit's `options` (the engine stores them with the deployment and
// reads `options.hooks`), and inlined into the component's own bundle as `__VITRAL_OPTIONS__`. They
// are stored in clear: never put a secret in them (read it from an environment variable).

/** Largest `options` the engine accepts, in bytes of compact JSON (`MAX_OPTIONS_BYTES`). */
export const MAX_OPTIONS_BYTES = 64 * 1024;

/**
 * Deepest nesting of objects and arrays in `options`, the options object itself counting as level
 * 1. The engine parses the whole deploy body with a JSON recursion limit, and the body already
 * wraps the options in three levels: deeper options would fail there with an unclear error.
 */
export const MAX_OPTIONS_DEPTH = 64;

/** The identifier a component's server code reads its options from. */
export const OPTIONS_GLOBAL = "__VITRAL_OPTIONS__";

/** Checked options: the compact JSON (`"{}"` when there are none) and whether there are any. */
export interface CheckedOptions {
  json: string;
  /** The options as sent: a plain copy, or `undefined` when there are none (nothing is sent). */
  value: Record<string, unknown> | undefined;
}

const IDENTIFIER = /^[A-Za-z_$][A-Za-z0-9_$]*$/;
const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;

function child(path: string, key: string): string {
  return IDENTIFIER.test(key) ? `${path}.${key}` : `${path}[${JSON.stringify(key)}]`;
}

/** Whether `value` is an object literal (or `Object.create(null)`), not a class instance. */
function isPlainObject(value: object): boolean {
  const proto: unknown = Object.getPrototypeOf(value);
  if (proto === null) return true;
  // `Object.prototype` of this realm or another one (a config evaluated elsewhere).
  return proto === Object.prototype || (Object.getPrototypeOf(proto) === null && (proto as { constructor?: { name?: unknown } }).constructor?.name === "Object");
}

function describe(value: unknown): string {
  if (typeof value === "function") return "a function";
  if (typeof value === "bigint") return "a bigint";
  if (typeof value === "symbol") return "a symbol";
  if (value === undefined) return "undefined";
  if (typeof value === "object" && value !== null) {
    const name = (Object.getPrototypeOf(value) as { constructor?: { name?: unknown } } | null)?.constructor?.name;
    return typeof name === "string" && name !== "" ? `a ${name} instance` : "an object with a custom prototype";
  }
  return String(value);
}

/** Throws a plain `Error` naming `path` when `value` is not plain JSON data. */
function check(value: unknown, path: string, ancestors: object[]): void {
  switch (typeof value) {
    case "string":
      if (value.includes("\0")) throw new Error(`${path} contains the NUL character (\\u0000)`);
      if (LONE_SURROGATE.test(value)) throw new Error(`${path} is not valid Unicode (a lone surrogate)`);
      return;
    case "boolean":
      return;
    case "number":
      if (!Number.isFinite(value)) throw new Error(`${path} is ${String(value)} (only finite integers are JSON options)`);
      if (!Number.isInteger(value)) throw new Error(`${path} must be an integer (got ${value}; the engine refuses fractions)`);
      if (!Number.isSafeInteger(value)) {
        throw new Error(`${path} is ${value}, beyond the safe integer range (±${Number.MAX_SAFE_INTEGER}); pass it as a string`);
      }
      return;
    case "object":
      break;
    default:
      throw new Error(`${path} is ${describe(value)} (options must be plain JSON data: no functions, undefined, bigint or symbols)`);
  }
  if (value === null) return;
  if (ancestors.length >= MAX_OPTIONS_DEPTH) throw new Error(`${path} nests deeper than ${MAX_OPTIONS_DEPTH} levels`);
  if (ancestors.includes(value)) throw new Error(`${path} refers back to itself (a cycle); options must be a tree of plain data`);
  ancestors.push(value);
  try {
    if (Object.getOwnPropertySymbols(value).length > 0) throw new Error(`${path} has symbol keys (options must be plain JSON data)`);
    if (Array.isArray(value)) {
      for (let i = 0; i < value.length; i++) {
        if (!(i in value)) throw new Error(`${path}[${i}] is a hole in the array (options must be plain JSON data)`);
        check(value[i], `${path}[${i}]`, ancestors);
      }
      return;
    }
    if (!isPlainObject(value)) {
      throw new Error(`${path} is ${describe(value)} (options must be plain JSON data: objects, arrays, strings, integers, booleans, null)`);
    }
    for (const [key, descriptor] of Object.entries(Object.getOwnPropertyDescriptors(value))) {
      if (!descriptor.enumerable) continue; // not serialized
      const inner = child(path, key);
      // In an object literal (the bundle's inlined options) `__proto__` sets the prototype, not a key.
      if (key === "__proto__") throw new Error(`key ${inner} is not allowed (\`__proto__\` is reserved in JavaScript objects)`);
      if (key.includes("\0")) throw new Error(`key ${inner} contains the NUL character (\\u0000)`);
      if (LONE_SURROGATE.test(key)) throw new Error(`key ${inner} is not valid Unicode (a lone surrogate)`);
      if (descriptor.get !== undefined || descriptor.set !== undefined) {
        throw new Error(`${inner} is a getter or setter (options must be plain JSON data)`);
      }
      check(descriptor.value, inner, ancestors);
    }
  } finally {
    ancestors.pop();
  }
}

/**
 * Checks the installation options of the component `name`. Throws a plain `Error` whose message
 * names the component and the option path (`component "orgs": options.hooks.x must be …`).
 */
export function checkOptions(name: string, options: unknown): CheckedOptions {
  const prefix = `component "${name}": `;
  if (options === null || typeof options !== "object" || Array.isArray(options)) {
    throw new Error(`${prefix}options must be an object`);
  }
  try {
    check(options, "options", []);
  } catch (err) {
    throw new Error(`${prefix}${err instanceof Error ? err.message : String(err)}`);
  }
  const json = JSON.stringify(options);
  const bytes = Buffer.byteLength(json, "utf8");
  if (bytes > MAX_OPTIONS_BYTES) {
    throw new Error(`${prefix}options are ${bytes} bytes of JSON (the engine accepts up to ${MAX_OPTIONS_BYTES})`);
  }
  if (json === "{}") return { json, value: undefined };
  return { json, value: JSON.parse(json) as Record<string, unknown> };
}
