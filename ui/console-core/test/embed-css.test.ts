/**
 * `./embed.css` must stay inside its container: every selector under
 * `.vc-embed`, no `@font-face`, and none of the host's semantic variables
 * redefined. The checker below is independent of the generator
 * (`scripts/embed-css.ts`) and resolves the file's own `@import`s, if any.
 */

import { describe, expect, test } from "bun:test";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { EMBED_CSS_PATH, renderEmbedCss } from "../scripts/embed-css";

const root = join(import.meta.dir, "..");
const pkg = JSON.parse(readFileSync(join(root, "package.json"), "utf8")) as { exports: Record<string, string> };

/** The file with its `@import`s inlined. Only relative imports inside this package are allowed. */
function resolveImports(path: string, seen = new Set<string>()): string {
  if (seen.has(path)) throw new Error(`import cycle at ${relative(root, path)}`);
  seen.add(path);
  const text = readFileSync(path, "utf8");
  return stripComments(text).replace(/@import\s+(?:url\()?\s*["']([^"']+)["']\s*\)?[^;]*;/g, (_, name: string) => {
    if (!name.startsWith(".")) throw new Error(`${relative(root, path)} imports ${name}, outside this package`);
    const target = join(dirname(path), name);
    if (relative(root, target).startsWith("..")) throw new Error(`${relative(root, path)} imports ${name}, outside this package`);
    return resolveImports(target, seen);
  });
}

function stripComments(css: string): string {
  return css.replace(/\/\*[\s\S]*?\*\//g, " ");
}

interface Found {
  selectors: string[];
  atRules: string[];
  declarations: string[];
}

/** Walk the blocks of comment-free CSS: style rule selectors, at-rule names, and declaration names. */
function scan(css: string, found: Found = { selectors: [], atRules: [], declarations: [] }): Found {
  let i = 0;
  while (i < css.length) {
    const open = css.indexOf("{", i);
    const semi = css.indexOf(";", i);
    if (semi >= 0 && (open < 0 || semi < open)) {
      const statement = css.slice(i, semi).trim();
      if (statement.startsWith("@")) found.atRules.push(statement.split(/\s/)[0] ?? statement);
      else if (statement) found.selectors.push(`(declaration outside a rule) ${statement}`);
      i = semi + 1;
      continue;
    }
    if (open < 0) {
      if (css.slice(i).trim()) found.selectors.push(`(trailing text) ${css.slice(i).trim()}`);
      break;
    }
    if (css.slice(i, open).includes("}")) throw new Error("unbalanced braces");
    const prelude = css.slice(i, open).trim();
    let depth = 0;
    let close = open;
    for (; close < css.length; close += 1) {
      if (css[close] === "{") depth += 1;
      else if (css[close] === "}" && --depth === 0) break;
    }
    if (depth !== 0) throw new Error("unbalanced braces");
    const body = css.slice(open + 1, close);
    if (prelude.startsWith("@")) {
      found.atRules.push(prelude.split(/[\s(]/)[0] ?? prelude);
      if (/^@(media|supports|container|layer)\b/.test(prelude)) scan(body, found);
      else if (!prelude.startsWith("@font-face")) found.selectors.push(`(unexpected block) ${prelude}`);
    } else if (body.includes("{")) {
      // Nesting would hide inner selectors from this check.
      found.selectors.push(`(nested rule) ${prelude}`);
    } else {
      found.selectors.push(...prelude.split(",").map((item) => item.trim().replace(/\s+/g, " ")));
      for (const declaration of body.split(";")) {
        const name = declaration.split(":")[0]?.trim();
        if (name) found.declarations.push(name);
      }
    }
    i = close + 1;
  }
  return found;
}

/** Variables the host's design system owns (shadcn names). */
const HOST_VARIABLE =
  /^--(background|foreground|card|card-foreground|popover|popover-foreground|primary|primary-foreground|secondary|secondary-foreground|muted|muted-foreground|accent|accent-foreground|destructive|destructive-foreground|border|input|ring|radius|chart-\d+|sidebar(-[\w-]+)?)$/;

const IN_SCOPE = /^\.vc-embed(?![\w-])/;

function problems(css: string): string[] {
  const found = scan(css);
  const out: string[] = [];
  for (const selector of found.selectors) if (!IN_SCOPE.test(selector)) out.push(`selector outside .vc-embed: ${selector}`);
  for (const rule of found.atRules) if (rule === "@font-face" || rule === "@import") out.push(`at-rule not allowed: ${rule}`);
  for (const name of found.declarations) if (HOST_VARIABLE.test(name)) out.push(`redefines host variable ${name}`);
  return out;
}

describe("embed.css", () => {
  const css = resolveImports(EMBED_CSS_PATH);

  test("is exported as ./embed.css", () => {
    expect(pkg.exports["./embed.css"]).toBe("./src/styles/embed.css");
    expect(existsSync(join(root, "src/styles/embed.css"))).toBe(true);
  });

  test("every selector is under .vc-embed; no @font-face; no host variables", () => {
    const found = scan(css);
    expect(found.selectors.length).toBeGreaterThan(150);
    expect(problems(css)).toEqual([]);
  });

  test("carries the theme tokens on the container and a light variant by data-theme", () => {
    const found = scan(css);
    expect(found.selectors).toContain(".vc-embed");
    expect(found.selectors).toContain('.vc-embed[data-theme="light"]');
    expect(found.declarations).toContain("--surface-1");
    expect(found.declarations).toContain("--danger");
  });

  test("carries every page's rules", () => {
    for (const page of ["data", "logs", "env", "keys", "sql-readers", "metrics"]) {
      expect(css).toContain(`.vc-embed .vc-page-${page}`);
    }
    expect(css).toContain(".vc-embed .vc-button");
    // Self-host chrome stays out.
    expect(css).not.toMatch(/\.vc-(shell|sidebar|topbar|login)\b/);
  });

  test("is up to date with scripts/embed-css.ts", () => {
    expect(readFileSync(EMBED_CSS_PATH, "utf8")).toBe(renderEmbedCss());
  });

  test("Bun's CSS bundler accepts it", async () => {
    const result = await Bun.build({ entrypoints: [EMBED_CSS_PATH], throw: false });
    expect(result.logs.filter((log) => log.level === "error")).toEqual([]);
    expect(result.success).toBe(true);
  });

  test("console.css imports the same shared files, so self-host and embed share their rules", () => {
    const console = readFileSync(join(root, "src/styles/console.css"), "utf8");
    for (const shared of ["./controls.css", "./pages.css"]) expect(console).toContain(`@import "${shared}";`);
  });
});

describe("embed.css checker", () => {
  test("flags globals, unscoped selectors, fonts, nesting, and host variables", () => {
    expect(problems(":root { --bg: #000; }")).toEqual(["selector outside .vc-embed: :root"]);
    expect(problems("html, body { margin: 0; }")).toHaveLength(2);
    expect(problems("#root { height: 100%; }")).toHaveLength(1);
    expect(problems("* { box-sizing: border-box; }")).toHaveLength(1);
    expect(problems(".vc-embed, .vc-button { color: red; }")).toEqual(["selector outside .vc-embed: .vc-button"]);
    expect(problems(".vc-embedded .x { color: red; }")).toHaveLength(1);
    expect(problems("[data-theme=\"light\"] .vc-embed { color: red; }")).toHaveLength(1);
    expect(problems("@media (max-width: 1px) { body { margin: 0; } }")).toEqual(["selector outside .vc-embed: body"]);
    expect(problems('@font-face { font-family: "X"; src: url(x.woff2); }')).toEqual(["at-rule not allowed: @font-face"]);
    expect(problems(".vc-embed { .x { color: red; } }")).toEqual(["selector outside .vc-embed: (nested rule) .vc-embed"]);
    expect(problems(".vc-embed { --primary: red; --radius: 4px; --bg: #000; }")).toEqual([
      "redefines host variable --primary",
      "redefines host variable --radius",
    ]);
    expect(problems(".vc-embed .vc-button, .vc-embed[data-theme=\"light\"] .vc-logo { color: red; }")).toEqual([]);
  });

  test("an @import is checked as its inlined contents", () => {
    // globals.css is self-host only: pulled into embed.css, it would fail the check.
    const globals = resolveImports(join(root, "src/styles/globals.css"));
    expect(problems(globals)).toContain("selector outside .vc-embed: :root");
    expect(problems(globals)).toContain("redefines host variable --background");
    // An import of another package cannot be checked, so it is refused.
    expect(() => resolveImports(join(root, "src/styles/console.css"))).toThrow(/outside this package/);
  });
});
