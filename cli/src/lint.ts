/**
 * Access lint for scene files. A text heuristic, not a program analysis, ported from the engine's
 * `src/access_lint.rs` (`check_source`) so the CLI can run it over sources before a push deploy
 * (in push mode the engine never sees the source files). Findings are warnings only.
 *
 * It flags, at file level:
 * - a public `query`, `mutation` or `httpAction` whose definition object has no `access` key
 *   ("missing access": what `VITRAL_ACCESS=enforce` rejects at load);
 * - a public `action` ("use internalAction": it cannot be called from outside and does not load
 *   in `enforce`);
 * - a `query` or `mutation` with `access: { custom: … }` whose inline `args` declares `tenantId`
 *   and whose definition never calls `requireMember` (nor an access helper of the same file),
 *   unless it carries `// vitral:public — reason`;
 * - a `vitral:public` or `vitral:access-helper` marker without a reason (fewer than 8 letters or
 *   digits).
 *
 * Comments, strings, template literals and regex literals are blanked (same length, same line
 * breaks) before any search, so a `requireMember(` or a `)` inside them never counts. A helper is a
 * file-level `function name(…)` that calls `requireMember` or another helper, or that carries
 * `// vitral:access-helper — reason` right before it. What it does not see (same as Rust): a
 * definition that is not at file level, a definition object that is not a literal or carries a
 * `...spread`, `args` from a variable or a spread, a helper in another file, a method or a
 * `const f = () => …`, and an `export default query(…)` with the marker above it.
 *
 * Residual differences from the Rust version:
 * - Offsets are UTF-16 code units instead of UTF-8 bytes. Every token the lint matches is ASCII,
 *   so findings, names and (1-based) line numbers are the same.
 * - Rust catches a panic per file and reports the file as skipped; this port is written not to
 *   throw on any input (tested on every prefix of a scene), but a caller should still guard it.
 * - `suggest`, `top_level_names`, `check_dir` and `warn_dir` are not ported: no `access`
 *   suggestions and no repeated file-level name check.
 */

export interface Finding {
  file: string;
  line: number;
  /** `query`, `mutation`, `httpAction` or `action`; `access-helper` for a marked helper without a reason. */
  kind: string;
  name: string;
  message: string;
}

const PUBLIC_TAG = "vitral:public";
const HELPER_TAG = "vitral:access-helper";
/** Minimum letters or digits in a marker's reason. */
const MIN_REASON = 8;
/**
 * Maximum nesting of templates inside templates. Beyond it the rest of the file is treated as
 * template text instead of recursing further.
 */
const MAX_TEMPLATE_NESTING = 64;

const ALPHANUMERIC = /[\p{Alphabetic}\p{N}]/u;

/** Is this reason enough? (at least 8 letters or digits, Unicode-aware, like Rust `char::is_alphanumeric`). */
export function reasonOk(reason: string): boolean {
  let count = 0;
  for (const ch of reason) {
    if (ALPHANUMERIC.test(ch)) {
      count += 1;
      if (count >= MIN_REASON) return true;
    }
  }
  return false;
}

export function formatFinding(f: Finding): string {
  return `${f.file}:${f.line}: ${f.kind} "${f.name}": ${f.message}`;
}

interface Comment {
  start: number;
  end: number;
  text: string;
}

/** The file with comments, strings and regex blanked out, plus the comments on their own. */
interface Scanned {
  code: string;
  comments: Comment[];
}

type Char = string | undefined;

function isIdent(c: Char): boolean {
  if (c === undefined || c.length !== 1) return false;
  const n = c.charCodeAt(0);
  return (
    (n >= 48 && n <= 57) || (n >= 65 && n <= 90) || (n >= 97 && n <= 122) || n === 95 /* _ */ || n === 36 /* $ */
  );
}

/** Rust `u8::is_ascii_whitespace`: space, tab, LF, FF, CR (not VT). */
function isAsciiWs(c: Char): boolean {
  return c === " " || c === "\t" || c === "\n" || c === "\r" || c === "\f";
}

/** Rust `char::is_whitespace` (the Unicode `White_Space` property). */
function isUnicodeWs(c: Char): boolean {
  if (c === undefined) return false;
  const n = c.codePointAt(0) ?? -1;
  return (
    (n >= 0x09 && n <= 0x0d) ||
    n === 0x20 ||
    n === 0x85 ||
    n === 0xa0 ||
    n === 0x1680 ||
    (n >= 0x2000 && n <= 0x200a) ||
    n === 0x2028 ||
    n === 0x2029 ||
    n === 0x202f ||
    n === 0x205f ||
    n === 0x3000
  );
}

function isOpen(c: Char): boolean {
  return c === "(" || c === "[" || c === "{";
}

function isClose(c: Char): boolean {
  return c === ")" || c === "]" || c === "}";
}

/** `s[a..b]`, or `null` where Rust `str::get` would return `None` (reversed or out-of-range). */
function getSlice(s: string, a: number, b: number): string | null {
  if (a > b || b > s.length || a < 0) return null;
  return s.slice(a, b);
}

function blank(code: string[], from: number, to: number): void {
  const end = Math.min(to, code.length);
  for (let k = from; k < end; k++) {
    if (code[k] !== "\n") code[k] = " ";
  }
}

/** End (exclusive) of a string that opens at `i` with `quote`. Stops at a line break. */
function skipString(b: string, start: number, quote: string): number {
  let i = start + 1;
  while (i < b.length) {
    const c = b[i];
    if (c === "\\") i += 2;
    else if (c === quote) return i + 1;
    else if (c === "\n") return i;
    else i += 1;
  }
  return b.length;
}

/** End (exclusive) of a template whose opening backtick is at `i`. */
function skipTemplate(b: string, start: number, nesting: number): number {
  if (nesting > MAX_TEMPLATE_NESTING) return b.length;
  let i = start + 1;
  while (i < b.length) {
    const c = b[i];
    if (c === "\\") i += 2;
    else if (c === "`") return i + 1;
    else if (c === "$" && b[i + 1] === "{") i = skipTemplateExpr(b, i + 2, nesting);
    else i += 1;
  }
  return b.length;
}

/** End (exclusive) of a `${ … }` whose content starts at `i`. */
function skipTemplateExpr(b: string, start: number, nesting: number): number {
  let depth = 1;
  let i = start;
  while (i < b.length) {
    const c = b[i];
    if (c === "{") {
      depth += 1;
    } else if (c === "}") {
      depth -= 1;
      if (depth === 0) return i + 1;
    } else if (c === "`") {
      i = skipTemplate(b, i, nesting + 1);
      continue;
    } else if (c === '"' || c === "'") {
      i = skipString(b, i, c);
      continue;
    }
    i += 1;
  }
  return b.length;
}

/** End (exclusive) of a regex that opens at `i`, or `null` if it does not close on the line. */
function skipRegex(b: string, start: number): number | null {
  let i = start + 1;
  let inClass = false;
  while (i < b.length) {
    const c = b[i];
    if (c === "\\") i += 1;
    else if (c === "[") inClass = true;
    else if (c === "]") inClass = false;
    else if (c === "/" && !inClass) return i + 1;
    else if (c === "\n") return null;
    i += 1;
  }
  return null;
}

const REGEX_KEYWORDS = new Set(["return", "typeof", "case", "in", "of"]);
const REGEX_PRECEDERS = "(,=:[!&|?{};+-*%<>~^";

/** Does a `/` at `at` open a regex (and not a division), judging by what comes before? */
function regexAllowed(code: string[], at: number): boolean {
  let j = at;
  while (j > 0 && isAsciiWs(code[j - 1])) j -= 1;
  if (j === 0) return true;
  const last = code[j - 1];
  if (isIdent(last)) {
    let k = j;
    while (k > 0 && isIdent(code[k - 1])) k -= 1;
    return REGEX_KEYWORDS.has(code.slice(k, j).join(""));
  }
  return last !== undefined && last.length === 1 && REGEX_PRECEDERS.includes(last);
}

function scan(source: string): Scanned {
  const b = source;
  const code = source.split("");
  const comments: Comment[] = [];
  let i = 0;
  while (i < b.length) {
    const c = b[i];
    if (c === "/" && b[i + 1] === "/") {
      const nl = b.indexOf("\n", i);
      const end = nl < 0 ? b.length : nl;
      comments.push({ start: i, end, text: b.slice(i, end) });
      blank(code, i, end);
      i = end;
    } else if (c === "/" && b[i + 1] === "*") {
      const p = b.indexOf("*/", i + 2);
      const end = p < 0 ? b.length : p + 2;
      comments.push({ start: i, end, text: b.slice(i, end) });
      blank(code, i, end);
      i = end;
    } else if (c === '"' || c === "'") {
      const end = skipString(b, i, c);
      blank(code, i + 1, Math.max(end - 1, i + 1));
      i = end;
    } else if (c === "`") {
      const end = skipTemplate(b, i, 0);
      blank(code, i + 1, Math.max(end - 1, i + 1));
      i = end;
    } else if (c === "/" && regexAllowed(code, i)) {
      const end = skipRegex(b, i);
      if (end !== null) {
        blank(code, i + 1, end - 1);
        i = end;
      } else {
        i += 1;
      }
    } else {
      i += 1;
    }
  }
  return { code: code.join(""), comments };
}

/** Index of the bracket that closes the one opening at `open`. */
function matching(code: string, open: number): number | null {
  let depth = 0;
  for (let i = Math.max(open, 0); i < code.length; i++) {
    const c = code[i];
    if (isOpen(c)) {
      depth += 1;
    } else if (isClose(c)) {
      depth -= 1;
      if (depth === 0) return i;
    }
  }
  return null;
}

function skipWs(code: string, start: number): number {
  let i = start;
  while (i < code.length && isAsciiWs(code[i])) i += 1;
  return i;
}

/** Index (exclusive) of the last non-space character before `end`. */
function backWs(code: string, endAt: number): number {
  let end = Math.min(endAt, code.length);
  while (end > 0 && isAsciiWs(code[end - 1])) end -= 1;
  return end;
}

/** Does `code[..end]` end with `suffix` (no word boundary check, like Rust `ends_with`)? */
function endsWithAt(code: string, end: number, suffix: string): boolean {
  return end >= suffix.length && code.slice(end - suffix.length, end) === suffix;
}

/** The identifier that starts at `i` (with a word boundary before it), if any. */
function identAt(code: string, i: number): string | null {
  if (i < 0 || i >= code.length) return null;
  if (!isIdent(code[i]) || (i > 0 && isIdent(code[i - 1]))) return null;
  let end = i;
  while (end < code.length && isIdent(code[end])) end += 1;
  return code.slice(i, end);
}

/**
 * Is there a `name(` in `code[from..to]`, with a word boundary and (unless `method`) no `.`
 * before it? `requireMember` is almost always called as a method (`ctx.auth.requireMember`).
 */
function calls(code: string, from: number, to: number, name: string, method: boolean): boolean {
  let i = from;
  while (i < to) {
    const id = identAt(code, i);
    if (id === null) {
      i += 1;
      continue;
    }
    if (id === name) {
      let back = i;
      while (back > from && isAsciiWs(code[back - 1])) back -= 1;
      const dotted = back > 0 && code[back - 1] === ".";
      const declared = endsWithAt(code, backWs(code, i), "function");
      if ((method || !dotted) && !declared && code[skipWs(code, i + id.length)] === "(") return true;
    }
    i += id.length;
  }
  return false;
}

function lineOf(source: string, offset: number): number {
  const end = Math.min(offset, source.length);
  let line = 1;
  for (let k = 0; k < end; k++) {
    if (source.charCodeAt(k) === 10) line += 1;
  }
  return line;
}

/** Comment text without `//`, `/*` or the closing `*\/`. */
function commentBody(text: string): string {
  let t = text.startsWith("//") ? text.slice(2) : text;
  t = t.startsWith("/*") ? t.slice(2) : t;
  return t.endsWith("*/") ? t.slice(0, -2) : t;
}

function firstChar(s: string): string | undefined {
  const cp = s.codePointAt(0);
  return cp === undefined ? undefined : String.fromCodePoint(cp);
}

function isMarkerPunct(c: Char): boolean {
  return c === ":" || c === "—" || c === "–" || c === "-";
}

/** First line of `s`, like Rust `str::lines().next().unwrap_or("")`. */
function firstLine(s: string): string {
  const nl = s.indexOf("\n");
  if (nl < 0) return s;
  const line = s.slice(0, nl);
  return line.endsWith("\r") ? line.slice(0, -1) : line;
}

/**
 * The reason written after marker `tag` in `text` (empty if none), or `null` if the comment does
 * not carry the marker.
 */
function markerReason(text: string, tag: string): string | null {
  const body = commentBody(text);
  let from = 0;
  for (;;) {
    const p = body.indexOf(tag, from);
    if (p < 0) return null;
    const rest = body.slice(p + tag.length);
    const next = firstChar(rest);
    let boundary: boolean;
    if (next === undefined) {
      boundary = true;
    } else if (isUnicodeWs(next) || next === ":" || next === "—" || next === "–") {
      boundary = true;
    } else if (next === "-") {
      const after = firstChar(rest.slice(1));
      boundary = after === undefined || isUnicodeWs(after);
    } else {
      boundary = false;
    }
    if (boundary) {
      let line = firstLine(rest);
      for (;;) {
        const ch = firstChar(line);
        if (ch === undefined || !(isUnicodeWs(ch) || isMarkerPunct(ch))) break;
        line = line.slice(ch.length);
      }
      return line;
    }
    from = p + tag.length;
  }
}

type Marker = "none" | "reasoned" | "bare";

/**
 * The comments inside `code[start..=end]` and those attached right before `start` (only
 * whitespace in between), nearest first.
 */
function markerComments(sc: Scanned, start: number, end: number): Comment[] {
  const found = sc.comments.filter((c) => c.start >= start && c.end <= end + 1);
  let pos = start;
  // Comments are already blank in `code`, so a whole multi-line block counts as "only whitespace".
  for (;;) {
    let hit: Comment | undefined;
    for (let k = sc.comments.length - 1; k >= 0; k--) {
      const c = sc.comments[k]!;
      if (c.end <= pos && onlyWs(sc.code, c.end, pos)) {
        hit = c;
        break;
      }
    }
    if (hit === undefined) break;
    found.push(hit);
    pos = hit.start;
  }
  return found;
}

function onlyWs(code: string, from: number, to: number): boolean {
  for (let k = from; k < to; k++) {
    if (!isAsciiWs(code[k])) return false;
  }
  return true;
}

/** Does a comment inside `code[start..=end]`, or attached right before `start`, carry `tag`? */
function marker(sc: Scanned, tag: string, start: number, end: number): Marker {
  let found: Marker = "none";
  for (const c of markerComments(sc, start, end)) {
    const reason = markerReason(c.text, tag);
    if (reason === null) continue;
    if (reasonOk(reason)) found = "reasoned";
    else if (found === "none") found = "bare";
  }
  return found;
}

interface Helper {
  name: string;
  /** Where it starts (including `async` / `export`). */
  start: number;
  /** Its `{ … }` body. */
  bodyFrom: number;
  bodyTo: number;
  access: boolean;
}

/** Where the word `word` ending at `end` starts (no space in between), with a word boundary before. */
function wordEndingAt(code: string, end: number, word: string): number | null {
  const start = end - word.length;
  if (start < 0) return null;
  return code.slice(start, end) === word && (start === 0 || !isIdent(code[start - 1])) ? start : null;
}

/** Start of the statement that puts `export` (or `export default`) before `start`, if any. */
function withExport(code: string, start: number): number {
  let end = backWs(code, start);
  const at = wordEndingAt(code, end, "default");
  if (at !== null) end = backWs(code, at);
  return wordEndingAt(code, end, "export") ?? start;
}

/**
 * Start of `[export] const|let|var name[: type] = ` if the call at `at` is what gets assigned;
 * otherwise `at`. So the marker above `export const x = query(…)` is seen.
 */
function statementStart(code: string, at: number): number {
  const eq = backWs(code, at);
  if (eq === 0 || code[eq - 1] !== "=") return at;
  // Backwards to the keyword, without crossing the end of the previous statement.
  for (let k = eq - 2; k >= 0; k--) {
    const c = code[k];
    if (c === ";" || c === "{" || c === "}" || c === "=" || c === "(" || c === ")") break;
    if (isIdent(c) && !isIdent(code[k + 1])) {
      for (const kw of ["const", "let", "var"]) {
        const start = wordEndingAt(code, k + 1, kw);
        if (start !== null) return withExport(code, start);
      }
    }
  }
  return at;
}

/** Skips `<…>` (type parameters) starting at `i`; the `>` of an arrow `=>` does not close. */
function skipAngles(code: string, i: number): number | null {
  let depth = 0;
  for (let j = i; j < code.length; j++) {
    const c = code[j];
    if (c === "<") {
      depth += 1;
    } else if (c === ">" && j > 0 && code[j - 1] === "=") {
      // arrow
    } else if (c === ">") {
      if (depth === 0) return null;
      depth -= 1;
      if (depth === 0) return j + 1;
    }
  }
  return null;
}

/**
 * The `{` that opens the body of a function whose parameters close at `paramsEnd`. With a return
 * type (`): Promise<{ a: number }> {`) the braces that are literal types are skipped.
 */
function bodyBrace(code: string, paramsEnd: number): number | null {
  let i = skipWs(code, paramsEnd + 1);
  if (code[i] !== ":") return code[i] === "{" ? i : null;
  i += 1;
  let angles = 0;
  while (i < code.length) {
    const c = code[i];
    if (c === "(" || c === "[") {
      const m = matching(code, i);
      if (m === null) return null;
      i = m;
    } else if (c === "<") {
      angles += 1;
    } else if (c === ">" && code[i - 1] !== "=") {
      angles = Math.max(0, angles - 1);
    } else if (c === ";") {
      return null;
    } else if (c === "{") {
      const p = backWs(code, i);
      const prev = p > 0 ? code[p - 1] : undefined;
      const literal =
        angles > 0 ||
        prev === ":" ||
        prev === "|" ||
        prev === "&" ||
        prev === "," ||
        prev === "<" ||
        (p > 1 && code.slice(p - 2, p) === "=>");
      if (!literal) return i;
      const m = matching(code, i);
      if (m === null) return null;
      i = m;
    }
    i += 1;
  }
  return null;
}

/** Name and body of `function name(…) { … }` whose `function` keyword is at `i`. */
function functionDecl(code: string, i: number): { name: string; from: number; to: number } | null {
  let after = skipWs(code, i + "function".length);
  if (code[after] === "*") after = skipWs(code, after + 1);
  const name = identAt(code, after);
  if (name === null) return null;
  let open = skipWs(code, after + name.length);
  if (code[open] === "<") {
    const end = skipAngles(code, open);
    if (end === null) return null;
    open = skipWs(code, end);
  }
  if (code[open] !== "(") return null;
  const paramsEnd = matching(code, open);
  if (paramsEnd === null) return null;
  const brace = bodyBrace(code, paramsEnd);
  if (brace === null) return null;
  const to = matching(code, brace);
  if (to === null) return null;
  return { name, from: brace, to };
}

type PublicKind = "query" | "mutation" | "httpAction" | "action";

/** A public kind, `"skipped"` for the internal ones (nobody calls them from outside), or `null`. */
function definition(name: string): PublicKind | "skipped" | null {
  switch (name) {
    case "query":
    case "mutation":
    case "httpAction":
    case "action":
      return name;
    case "internalQuery":
    case "internalMutation":
    case "internalAction":
      return "skipped";
    default:
      return null;
  }
}

/**
 * What the definition says about `access`: `missing` (no key), `custom` (`access: { custom: … }`),
 * `other` (any other declaration; the load checks its shape), `unknown` (a spread, or not a literal).
 */
type Declared = "missing" | "custom" | "other" | "unknown";

/**
 * Is `i` the position of key `key:` (or `key,` / `key }` shorthand, or quoted `"key":`) of the
 * definition object? Returns where the value after `key:` starts, `"short"` for the shorthand, or
 * `null` if it is not the key. `source` is the original text: in `code` string contents are blank.
 */
function keyValueAt(code: string, source: string, i: number, key: string): number | "short" | null {
  const keyPosition = (at: number): boolean => {
    const p = Math.max(backWs(code, at) - 1, 0);
    return code[p] === "{" || code[p] === ",";
  };
  const q = code[i];
  if (q === '"' || q === "'") {
    const end = i + 1 + key.length;
    const quoted = end <= source.length && source.slice(i + 1, end) === key && source[end] === q;
    const colon = skipWs(code, end + 1);
    return quoted && keyPosition(i) && code[colon] === ":" ? skipWs(code, colon + 1) : null;
  }
  if (identAt(code, i) !== key || !keyPosition(i)) return null;
  const next = skipWs(code, i + key.length);
  const c = code[next];
  if (c === ":") return skipWs(code, next + 1);
  if (c === "," || c === "}") return "short";
  return null;
}

function declaredAccess(sc: Scanned, source: string, open: number, close: number): Declared {
  const code = sc.code;
  let depth = 0;
  let object = false;
  let spread = false;
  for (let i = open; i < close; i++) {
    const c = code[i];
    if (isOpen(c)) {
      depth += 1;
      if (depth === 2 && c === "{") object = true;
    } else if (isClose(c)) {
      depth -= 1;
    } else if (depth === 2) {
      if (code.startsWith("...", i)) {
        spread = true;
      } else {
        const value = keyValueAt(code, source, i, "access");
        if (value !== null) {
          if (typeof value === "number" && code[value] === "{") {
            const end = matching(code, value);
            if (end !== null && hasKey(sc, source, value, end, "custom")) return "custom";
          }
          return "other";
        }
      }
    }
  }
  return spread || !object ? "unknown" : "missing";
}

/** The string literal that is the value of `key` at the first level of the definition object. */
function stringField(sc: Scanned, source: string, open: number, close: number, key: string): string | null {
  const code = sc.code;
  let depth = 0;
  for (let i = open; i < close; i++) {
    const c = code[i];
    if (isOpen(c)) {
      depth += 1;
    } else if (isClose(c)) {
      depth -= 1;
    } else if (depth === 2) {
      const at = keyValueAt(code, source, i, key);
      if (typeof at === "number") {
        const q = code[at];
        if (q === '"' || q === "'") {
          const end = skipString(source, at, q);
          return getSlice(source, at + 1, Math.max(end - 1, 0));
        }
      }
    }
  }
  return null;
}

/** The name the engine registers the route under: `http:<METHOD> <path>` (with `*` for a prefix). */
function httpName(sc: Scanned, source: string, open: number, close: number): string {
  const method = (stringField(sc, source, open, close, "method") ?? "").toUpperCase();
  const prefix = stringField(sc, source, open, close, "pathPrefix");
  const path = prefix ?? stringField(sc, source, open, close, "path") ?? "";
  const star = prefix !== null ? "*" : "";
  return `http:${method} ${path}${star}`;
}

/** The `{` of the fields object after `args:` in `code[at..]`: `{ … }` or `v.object({ … })`. */
function argsObject(code: string, at: number): number | null {
  const obj = skipWs(code, at);
  if (code[obj] === "{") return obj;
  let j = obj;
  for (const part of ["v", ".", "object", "("]) {
    j = skipWs(code, j);
    if (!code.startsWith(part, Math.min(j, code.length))) return null;
    j += part.length;
  }
  const inner = skipWs(code, j);
  return code[inner] === "{" ? inner : null;
}

/** Does the definition object `open..=close` declare `args: { …, tenantId: … }` inline? */
function declaresTenantId(sc: Scanned, source: string, open: number, close: number): boolean {
  const code = sc.code;
  let depth = 0;
  for (let i = open; i < close; i++) {
    const c = code[i];
    if (isOpen(c)) {
      depth += 1;
    } else if (isClose(c)) {
      depth -= 1;
    } else if (depth === 2 && identAt(code, i) === "args") {
      // Only the definition's `args:` key; a loose `args` (`handler: args => …`) keeps going.
      const p = Math.max(backWs(code, i) - 1, 0);
      const keyPosition = code[p] === "{" || code[p] === ",";
      const colon = skipWs(code, i + "args".length);
      if (keyPosition && code[colon] === ":") {
        const obj = argsObject(code, colon + 1);
        if (obj === null) return false;
        const end = matching(code, obj);
        if (end === null) return false;
        return hasKey(sc, source, obj, end, "tenantId");
      }
    }
  }
  return false;
}

/** Does the object `open..=close` have key `key` at its first level (quoted or not)? */
function hasKey(sc: Scanned, source: string, open: number, close: number, key: string): boolean {
  const code = sc.code;
  let depth = 0;
  for (let i = open; i < close; i++) {
    const c = code[i];
    if (isOpen(c)) {
      depth += 1;
    } else if (isClose(c)) {
      depth -= 1;
    } else if (depth === 1) {
      const quoted = c === '"' || c === "'";
      const len = quoted ? key.length + 2 : key.length;
      const ok = quoted
        ? source.slice(i + 1, i + 1 + key.length) === key && source[i + 1 + key.length] === c
        : identAt(code, i) === key;
      if (ok && code[skipWs(code, i + len)] === ":") {
        let back = i;
        while (back > open + 1 && isAsciiWs(code[back - 1])) back -= 1;
        const prev = code[back - 1];
        if (prev === "{" || prev === ",") return true;
      }
    }
  }
  return false;
}

/** Name of the definition: the string right after the parenthesis. */
function defName(source: string, code: string, open: number): string {
  const at = skipWs(code, open + 1);
  const q = code[at];
  if (q === '"' || q === "'") {
    const end = skipString(source, at, q);
    return getSlice(source, at + 1, Math.max(end - 1, 0)) ?? "?";
  }
  return "?";
}

function missingMessage(kind: string, hasTenant: boolean): string {
  let fix: string;
  if (kind === "httpAction") {
    fix = 'add access: { public: "reason" } (signed webhook), "user" or "project"';
  } else if (hasTenant) {
    fix = 'takes tenantId; if its handler already calls requireMember(args.tenantId), add access: "member"';
  } else {
    fix = 'if a user credential is enough, add access: "user"; if it is open on purpose, access: { public: "reason" }';
  }
  return `missing access: ${fix}`;
}

interface Def {
  kind: PublicKind;
  /** Where the statement starts (for markers above `export const x = …`). */
  stmt: number;
  /** Where the call's name starts. */
  start: number;
  /** The call's closing parenthesis. */
  close: number;
}

/** The public definitions and the helpers (file-level `function`) of a scanned file. */
function collect(code: string): { helpers: Helper[]; defs: Def[] } {
  const helpers: Helper[] = [];
  const defs: Def[] = [];
  let depth = 0;
  let i = 0;
  while (i < code.length) {
    const c = code[i];
    if (isOpen(c)) depth += 1;
    else if (isClose(c)) depth -= 1;
    const id = depth === 0 ? identAt(code, i) : null;
    if (id === null) {
      i += 1;
      continue;
    }
    const before = backWs(code, i);
    // `ctx.db.query(`, `function query(`: not a scene definition.
    const dotted = endsWithAt(code, before, ".") || endsWithAt(code, before, "function");
    const open = skipWs(code, i + id.length);
    const called = !dotted && code[open] === "(";
    const def = definition(id);
    if (def !== null && called) {
      const close = matching(code, open);
      if (close !== null) {
        if (def !== "skipped") defs.push({ kind: def, stmt: statementStart(code, i), start: i, close });
        // The rest of the definition is at depth > 0: skip it whole.
        i = close + 1;
        continue;
      }
    }
    if (id === "function") {
      const decl = functionDecl(code, i);
      if (decl !== null) {
        const start = withExport(code, wordEndingAt(code, before, "async") ?? i);
        helpers.push({ name: decl.name, start, bodyFrom: decl.from, bodyTo: decl.to, access: false });
      }
    }
    i += id.length;
  }
  return { helpers, defs };
}

/** Lints the source of one scene file. `file` is only used to label the findings. */
export function lintSource(file: string, source: string): Finding[] {
  const sc = scan(source);
  const code = sc.code;
  const { helpers, defs } = collect(code);
  const findings: Finding[] = [];

  // A helper grants access if it carries the marker, calls `requireMember`, or calls another helper.
  for (const h of helpers) {
    switch (marker(sc, HELPER_TAG, h.start, h.start)) {
      case "reasoned":
        h.access = true;
        break;
      case "bare":
        findings.push({
          file,
          line: lineOf(source, h.start),
          kind: "access-helper",
          name: h.name,
          message: `"// ${HELPER_TAG}" needs a reason of at least ${MIN_REASON} letters or digits; write why this function checks access`,
        });
        break;
      case "none":
        h.access = calls(code, h.bodyFrom, h.bodyTo, "requireMember", true);
        break;
    }
  }
  for (;;) {
    const granted = helpers.filter((h) => h.access).map((h) => h.name);
    let changed = false;
    for (const h of helpers) {
      if (h.access) continue;
      if (granted.some((g) => calls(code, h.bodyFrom, h.bodyTo, g, false))) {
        h.access = true;
        changed = true;
      }
    }
    if (!changed) break;
  }

  for (const { kind, stmt, start, close } of defs) {
    const open = skipWs(code, start + kind.length);
    const name = kind === "httpAction" ? httpName(sc, source, open, close) : defName(source, code, open);
    const line = lineOf(source, start);
    const finding = (message: string): Finding => ({ file, line, kind, name, message });
    if (kind === "action") {
      findings.push(
        finding("public action: it cannot be called from outside and does not load in enforce; use internalAction"),
      );
      continue;
    }
    const declared = declaredAccess(sc, source, open, close);
    if (declared === "missing") {
      findings.push(finding(missingMessage(kind, declaresTenantId(sc, source, open, close))));
      continue;
    }
    if (declared !== "custom") continue;
    if (!declaresTenantId(sc, source, open, close)) continue;
    const checked =
      calls(code, open, close, "requireMember", true) ||
      helpers.some((h) => h.access && calls(code, open, close, h.name, false));
    const m = marker(sc, PUBLIC_TAG, stmt, close);
    if (m === "bare") {
      findings.push(
        finding(
          `"// ${PUBLIC_TAG}" needs a reason of at least ${MIN_REASON} letters or digits; write why it does not call requireMember`,
        ),
      );
    } else if (m === "none" && !checked) {
      findings.push(
        finding(
          `access custom with tenantId in args and no ctx.auth.requireMember; call it (or a helper marked ` +
            `"// ${HELPER_TAG} — reason") or mark the function with "// ${PUBLIC_TAG} — reason"`,
        ),
      );
    }
  }
  // Stable sort by line, like Rust `sort_by_key`.
  findings.sort((a, b) => a.line - b.line);
  return findings;
}
