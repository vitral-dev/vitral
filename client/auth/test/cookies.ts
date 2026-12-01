// A test cookie jar for the proxy. Not a test file.

export interface SetCookie {
  name: string;
  value: string;
  /** Lowercase attribute → value ("" for a flag). */
  attrs: Map<string, string>;
}

export function parseSetCookie(line: string): SetCookie {
  const [pair, ...rest] = line.split(";");
  const eq = pair.indexOf("=");
  const name = pair.slice(0, eq).trim();
  const value = pair.slice(eq + 1).trim();
  const attrs = new Map<string, string>();
  for (const part of rest) {
    const i = part.indexOf("=");
    const key = (i < 0 ? part : part.slice(0, i)).trim().toLowerCase();
    if (key) attrs.set(key, i < 0 ? "" : part.slice(i + 1).trim());
  }
  return { name, value, attrs };
}

/**
 * Applies `Set-Cookie` like a browser (to the extent used here): `Max-Age=0` deletes. Rejects a
 * `__Host-` cookie without `Secure`, with `Domain`, or with a `Path` other than `/`.
 */
export function cookieJar() {
  const map = new Map<string, string>();
  const seen: SetCookie[] = [];
  return {
    map,
    /** Every applied `Set-Cookie`, in order. */
    seen,
    apply(source: Response | Headers): SetCookie[] {
      const headers = source instanceof Response ? source.headers : source;
      const out: SetCookie[] = [];
      for (const line of headers.getSetCookie()) {
        const c = parseSetCookie(line);
        if (c.name.startsWith("__Host-")) {
          if (!c.attrs.has("secure") || c.attrs.has("domain") || c.attrs.get("path") !== "/") {
            throw new Error(`__Host- cookie rejected: ${c.name}`);
          }
        }
        seen.push(c);
        out.push(c);
        const maxAge = c.attrs.get("max-age");
        if (maxAge !== undefined && Number(maxAge) <= 0) map.delete(c.name);
        else map.set(c.name, c.value);
      }
      return out;
    },
    /** The `Cookie` header, or null when there are no cookies. */
    header(): string | null {
      if (map.size === 0) return null;
      return [...map].map(([k, v]) => `${k}=${v}`).join("; ");
    },
    get(name: string): string | undefined {
      return map.get(name);
    },
    clear() {
      map.clear();
    },
  };
}

export type CookieJar = ReturnType<typeof cookieJar>;
