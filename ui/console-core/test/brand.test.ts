/** The console's theme files are copies of the official ones, not redrawings. */

import { describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const assets = join(import.meta.dir, "../src/assets");
const styles = join(import.meta.dir, "../src/styles");

function sha256(path: string): string {
  return createHash("sha256").update(readFileSync(path)).digest("hex");
}

describe("brand", () => {
  test("font files match the hashes in fonts/SOURCE.md", () => {
    const source = readFileSync(join(assets, "fonts/SOURCE.md"), "utf8");
    const rows = [...source.matchAll(/^\| `([^`]+)` \| `[^`]+` \| `([0-9a-f]{64})` \|$/gm)];
    expect(rows.map((row) => row[1])).toEqual(["Geist-Variable.woff2", "GeistMono-Variable.woff2", "OFL.txt"]);
    for (const [, file, hash] of rows) expect(sha256(join(assets, "fonts", file ?? ""))).toBe(hash ?? "");
  });

  test("fonts.css points at the bundled files", () => {
    const css = readFileSync(join(styles, "fonts.css"), "utf8");
    expect(css).toContain('url("../assets/fonts/Geist-Variable.woff2")');
    expect(css).toContain('url("../assets/fonts/GeistMono-Variable.woff2")');
  });

  test("tokens carry the brand colors and the light theme", () => {
    const css = readFileSync(join(styles, "tokens.css"), "utf8");
    for (const value of ["--plomo: #0d1017", "--cobalt: #1f44d6", "--amber: #f5a623", '[data-theme="light"]']) {
      expect(css).toContain(value);
    }
  });

  test("the logos differ only in the lead and secondary fills", () => {
    const dark = readFileSync(join(assets, "brand/vitral-logo-traslape-a-ondark.svg"), "utf8");
    const light = readFileSync(join(assets, "brand/vitral-logo-traslape-a.svg"), "utf8");
    expect(dark.replaceAll("#e8eaf0", "LEAD").replaceAll("#9aa2b2", "DEV")).toBe(
      light.replaceAll("#0d1017", "LEAD").replaceAll("#535b6b", "DEV"),
    );
  });

  test("the console maps the data browser's semantic variables onto the theme tokens", () => {
    // console.css and the local files it imports (the mapping lives in globals.css).
    const entry = readFileSync(join(styles, "console.css"), "utf8");
    expect(entry).toContain('@import "./globals.css";');
    const local = [...entry.matchAll(/@import "\.\/([^"]+)";/g)].map((match) => readFileSync(join(styles, match[1] ?? ""), "utf8"));
    const css = [entry, ...local].join("\n");
    for (const name of ["background", "foreground", "muted", "border", "ring", "card", "accent", "destructive", "input"]) {
      expect(css).toMatch(new RegExp(`--${name}: `));
    }
    expect(css).toContain("--primary: var(--cobalt)");
    expect(css).toContain("--background: var(--bg)");
  });
});
