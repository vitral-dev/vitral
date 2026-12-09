/**
 * Frontier checks. This package is the open console: it must not name or
 * import managed-only products or private code. These are text checks over
 * the package's own sources and docs, not over node_modules.
 *
 * One exception: the products that exist only on the hosted Vitral Cloud
 * are listed, by name, in `src/upsell/catalog.ts` (the console's optional
 * "available on Vitral Cloud" links). Only those three names, and only in
 * that file; every other term stays forbidden there too, and the file may
 * not import anything.
 */

import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";

const root = join(import.meta.dir, "..");

function walk(dir: string): string[] {
  const out: string[] = [];
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) out.push(...walk(path));
    else out.push(path);
  }
  return out;
}

const TEXT = /\.(ts|tsx|css|md|json|html)$/;
const sources = [...walk(join(root, "src")), ...walk(join(root, "scripts"))].filter((path) => TEXT.test(path));
const docs = [join(root, "README.md"), join(root, "package.json")];

const FORBIDDEN: [string, RegExp][] = [
  ["AppearKit", /appear\s*kit/i],
  ["Stripe", /\bstripe\b/i],
  ["AppSumo", /app\s*sumo/i],
  ["WhatsApp", /whats\s*app/i],
  ["Knowledge", /\bknowledge\b/i],
  ["SI Gateway", /\bsi[\s_-]*gateway\b/i],
  ["billing", /\bbilling\b/i],
  ["Prisma", /\bprisma\b/i],
  // A different word from the one above: each pattern matches only its own.
  ["Prism", /\bprism\b/i],
  ["Better Auth", /better[\s-]*auth/i],
  ["Next.js", /\bnext\/(?:router|navigation|server|headers)\b/],
];

/** The one file allowed to name hosted-only products, and the names it may use. */
const UPSELL_CATALOG = "src/upsell/catalog.ts";
const UPSELL_NAMES: ReadonlySet<string> = new Set(["WhatsApp", "Knowledge", "SI Gateway"]);

/** Forbidden terms in one file, by its path relative to the package root. */
function frontierHits(path: string, text: string): string[] {
  const hits: string[] = [];
  for (const [label, pattern] of FORBIDDEN) {
    if (path === UPSELL_CATALOG && UPSELL_NAMES.has(label)) continue;
    if (pattern.test(text)) hits.push(`${path}: ${label}`);
  }
  return hits;
}

describe("frontier", () => {
  test("the scan covers the package", () => {
    expect(sources.length).toBeGreaterThan(20);
    expect(sources.some((path) => path.endsWith("registry.ts"))).toBe(true);
  });

  test("sources and docs do not mention managed-only products", () => {
    const hits = [...sources, ...docs].flatMap((path) => frontierHits(relative(root, path), readFileSync(path, "utf8")));
    expect(hits).toEqual([]);
  });

  test("the hosted-only names are allowed in the upsell catalog only", () => {
    // The exemption is in use: the catalog is scanned and names the products.
    expect(sources.some((path) => relative(root, path) === UPSELL_CATALOG)).toBe(true);
    const catalog = readFileSync(join(root, UPSELL_CATALOG), "utf8");
    for (const [label, pattern] of FORBIDDEN) if (UPSELL_NAMES.has(label)) expect(pattern.test(catalog)).toBe(true);
    expect(frontierHits(UPSELL_CATALOG, catalog)).toEqual([]);
    // Each name anywhere else still fails, including next to the catalog and in the English messages.
    const elsewhere = ["src/upsell/cloud-url.ts", "src/i18n/en.ts", "src/ui/upsell/LockedFeatureCard.tsx", "src/ui/shell/Shell.tsx", "README.md"];
    for (const path of elsewhere) {
      expect(frontierHits(path, "WhatsApp API")).toEqual([`${path}: WhatsApp`]);
      expect(frontierHits(path, "whatsapp-api")).toEqual([`${path}: WhatsApp`]);
      expect(frontierHits(path, "Knowledge")).toEqual([`${path}: Knowledge`]);
      expect(frontierHits(path, "si-gateway")).toEqual([`${path}: SI Gateway`]);
    }
    // A look-alike path does not get the exemption.
    expect(frontierHits("src/upsell/catalog.tsx", "SI Gateway")).toEqual(["src/upsell/catalog.tsx: SI Gateway"]);
    expect(frontierHits(`./${UPSELL_CATALOG}`, "Knowledge")).toEqual([`./${UPSELL_CATALOG}: Knowledge`]);
    // Every other forbidden term stays forbidden in the catalog.
    for (const [label] of FORBIDDEN.filter(([label]) => !UPSELL_NAMES.has(label))) {
      const sample = { AppearKit: "AppearKit", Stripe: "stripe", AppSumo: "AppSumo", billing: "billing", Prisma: "prisma", Prism: "prism", "Better Auth": "better-auth", "Next.js": "next/router" }[label];
      expect(sample).toBeDefined();
      expect(frontierHits(UPSELL_CATALOG, sample ?? "")).toEqual([`${UPSELL_CATALOG}: ${label}`]);
    }
  });

  test("the upsell catalog imports nothing", () => {
    const catalog = readFileSync(join(root, UPSELL_CATALOG), "utf8");
    expect(catalog).not.toMatch(/^\s*import\b/m);
    expect(catalog).not.toMatch(/\bimport\s*\(/);
    expect(catalog).not.toMatch(/\brequire\s*\(/);
    expect(catalog).not.toMatch(/\bexport\s[^;]*?\bfrom\s+["']/);
  });

  test("the open UI packages next to this one keep out the same private name", () => {
    const pattern = FORBIDDEN.find(([label]) => label === "Prism")?.[1];
    expect(pattern).toBeDefined();
    const siblings = ["data-browser", "auth-ui"].map((name) => join(root, "..", name));
    const files = siblings.flatMap((dir) => [...walk(join(dir, "src")), join(dir, "README.md")]).filter((path) => TEXT.test(path));
    expect(files.length).toBeGreaterThan(5);
    const hits = files.filter((path) => pattern?.test(readFileSync(path, "utf8"))).map((path) => relative(join(root, ".."), path));
    expect(hits).toEqual([]);
  });

  test("the two similar patterns do not overlap", () => {
    const prism = FORBIDDEN.find(([label]) => label === "Prism")?.[1];
    const prisma = FORBIDDEN.find(([label]) => label === "Prisma")?.[1];
    expect(prism?.test("PRISM")).toBe(true);
    expect(prism?.test("import { PrismaClient }")).toBe(false);
    expect(prism?.test("prisma")).toBe(false);
    expect(prisma?.test("prisma")).toBe(true);
  });

  test("imports stay inside the open dependency set", () => {
    const allowed = [
      /^\.{1,2}\//,
      /^react$/,
      /^react\/jsx-runtime$/,
      /^react-dom\/client$/,
      /^@vitral-dev\/data-browser\/(core|react|styles\.css|messages\/en\.json)$/,
      /^bun$/,
      /^node:(fs|fs\/promises|path)$/,
      /^typescript$/,
    ];
    const bad: string[] = [];
    const specifier = /(?:import|export)\s[^"';]*?from\s+["']([^"']+)["']|import\s+["']([^"']+)["']|@import\s+["']([^"']+)["']/g;
    for (const path of sources.filter((item) => /\.(ts|tsx|css)$/.test(item))) {
      const text = readFileSync(path, "utf8");
      for (const match of text.matchAll(specifier)) {
        const name = match[1] ?? match[2] ?? match[3] ?? "";
        if (!allowed.some((pattern) => pattern.test(name))) bad.push(`${relative(root, path)}: ${name}`);
      }
    }
    expect(bad).toEqual([]);
  });

  test("browser code never addresses the engine or carries a credential", () => {
    const browser = sources.filter((path) => /src\/(ui|client)\//.test(path) && /\.(ts|tsx)$/.test(path));
    expect(browser.length).toBeGreaterThan(5);
    const hits: string[] = [];
    for (const path of browser) {
      const text = readFileSync(path, "utf8");
      for (const pattern of [/:8787/, /\bBearer\b/, /["'`]authorization["'`]/i, /localStorage/, /sessionStorage/]) {
        if (pattern.test(text)) hits.push(`${relative(root, path)}: ${pattern}`);
      }
      // Engine paths appear only behind the console proxy prefix.
      for (const match of text.matchAll(/["'`]\/admin\//g)) hits.push(`${relative(root, path)}: bare /admin/ at ${match.index}`);
    }
    expect(hits).toEqual([]);
  });

  test("the host needs only src/host, src/server, and src/protocol.ts at runtime (the Dockerfile copies just those)", () => {
    const runtime = sources.filter((path) => /\/src\/(host|server)\/[^/]+\.ts$/.test(path) || path.endsWith("/src/protocol.ts"));
    expect(runtime.some((path) => path.endsWith("/src/host/main.ts"))).toBe(true);
    const bad: string[] = [];
    for (const path of runtime) {
      const text = readFileSync(path, "utf8");
      for (const match of text.matchAll(/(?:import|export)\s[^"';]*?from\s+["']([^"']+)["']/g)) {
        const name = match[1] ?? "";
        if (/^node:(fs|path)$/.test(name) || name === "bun") continue;
        const target = relative(join(root, "src"), join(path, "..", name));
        if (!name.startsWith(".") || !/^(host\/|server(\/|$)|protocol$)/.test(target)) bad.push(`${relative(root, path)}: ${name}`);
      }
    }
    expect(bad).toEqual([]);
    const dockerfile = readFileSync(join(root, "Dockerfile"), "utf8");
    for (const copied of ["src/protocol.ts", "src/server", "src/host", "dist"]) expect(dockerfile).toContain(`/src/console-core/${copied} `);
    expect(dockerfile).not.toMatch(/CONSOLE_DEV/);
    expect(dockerfile).toContain('CMD ["bun", "src/host/main.ts"]');
  });

  test("only the host entry reads the environment", () => {
    const readers = sources.filter((path) => path.includes("/src/") && /process\.env/.test(readFileSync(path, "utf8")));
    expect(readers.map((path) => relative(root, path)).sort()).toEqual(["src/host/main.ts"]);
  });
});
