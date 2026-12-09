/**
 * Every user-visible string of the shell and the pages comes from the
 * message catalog (`src/i18n`), so a host can translate it. This scan fails
 * on new hard-coded text in JSX: text children, string expressions rendered
 * as children, and user-visible attributes (`aria-label`, `title`,
 * `placeholder`, …). The data browser page is out of scope: it has its own
 * catalog.
 */

import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";
import ts from "typescript";

const root = join(import.meta.dir, "..");
const SCANNED = ["src/ui/pages/logs", "src/ui/pages/keys", "src/ui/pages/env", "src/ui/pages/sql-readers", "src/ui/pages/metrics", "src/ui/shell"];

/**
 * Text that stays as written in every language: values the engine sends
 * and shows as-is (env sources) and quantile names. Keep this list short;
 * anything a reader would translate belongs in the catalog.
 */
const ALLOWED = new Set(["container", "table", "table (overrides container)", "p50", "p90", "p99"]);

const VISIBLE_ATTRIBUTES = new Set(["aria-label", "aria-description", "aria-placeholder", "aria-roledescription", "aria-valuetext", "title", "placeholder", "alt", "label"]);

const LETTER = /\p{L}/u;

interface Hit {
  file: string;
  line: number;
  text: string;
}

function walk(dir: string): string[] {
  const out: string[] = [];
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) out.push(...walk(path));
    else if (/\.tsx?$/.test(name)) out.push(path);
  }
  return out;
}

/** Literal text pieces of an expression that would end up rendered as is. */
function literalTexts(node: ts.Expression): string[] {
  if (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node)) return [node.text];
  if (ts.isTemplateExpression(node)) return [node.head.text, ...node.templateSpans.map((span) => span.literal.text)];
  if (ts.isParenthesizedExpression(node)) return literalTexts(node.expression);
  if (ts.isConditionalExpression(node)) return [...literalTexts(node.whenTrue), ...literalTexts(node.whenFalse)];
  if (ts.isBinaryExpression(node)) {
    const kind = node.operatorToken.kind;
    if (kind === ts.SyntaxKind.AmpersandAmpersandToken) return literalTexts(node.right);
    if (kind === ts.SyntaxKind.BarBarToken || kind === ts.SyntaxKind.QuestionQuestionToken || kind === ts.SyntaxKind.PlusToken) {
      return [...literalTexts(node.left), ...literalTexts(node.right)];
    }
  }
  return [];
}

/** Hard-coded user-visible strings in one TSX source. */
export function scanSource(file: string, source: string): Hit[] {
  const sourceFile = ts.createSourceFile(file, source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const hits: Hit[] = [];
  const report = (node: ts.Node, text: string) => {
    const trimmed = text.replace(/\s+/g, " ").trim();
    if (!LETTER.test(trimmed) || ALLOWED.has(trimmed)) return;
    hits.push({ file, line: sourceFile.getLineAndCharacterOfPosition(node.getStart()).line + 1, text: trimmed });
  };
  const visit = (node: ts.Node) => {
    if (ts.isJsxText(node)) {
      report(node, node.text);
    } else if (ts.isJsxExpression(node) && node.expression && (ts.isJsxElement(node.parent) || ts.isJsxFragment(node.parent))) {
      for (const text of literalTexts(node.expression)) report(node, text);
    } else if (ts.isJsxAttribute(node) && VISIBLE_ATTRIBUTES.has(node.name.getText(sourceFile)) && node.initializer) {
      const init = node.initializer;
      if (ts.isStringLiteral(init)) report(init, init.text);
      else if (ts.isJsxExpression(init) && init.expression) for (const text of literalTexts(init.expression)) report(init, text);
    }
    ts.forEachChild(node, visit);
  };
  visit(sourceFile);
  return hits;
}

const files = SCANNED.flatMap((dir) => walk(join(root, dir)));

describe("translatable text", () => {
  test("the scan covers the shell and the five pages", () => {
    for (const dir of SCANNED) expect(files.some((file) => file.startsWith(join(root, dir)))).toBe(true);
    expect(files.some((file) => file.includes("data-browser"))).toBe(false);
  });

  test("the scanner finds hard-coded text in children and visible attributes", () => {
    const sample = `
      export function Sample({ on, n }: { on: boolean; n: number }) {
        return (
          <div title="Tooltip text" data-kind="plain-data">
            Plain text
            <span aria-label={\`Label \${n}\`}>{on ? "Yes" : "No"}</span>
            <input placeholder="type here" />
            {on && "Shown"}
            {n} — 100
          </div>
        );
      }`;
    expect(scanSource("sample.tsx", sample).map((hit) => hit.text)).toEqual(["Tooltip text", "Plain text", "Label", "Yes", "No", "type here", "Shown"]);
  });

  test("no hard-coded user-visible strings in the shell and the pages", () => {
    const hits = files.flatMap((file) => scanSource(relative(root, file), readFileSync(file, "utf8")));
    expect(hits.map((hit) => `${hit.file}:${hit.line}: ${hit.text}`)).toEqual([]);
  });

  test("every allowlist entry is still used", () => {
    const texts = files.map((file) => readFileSync(file, "utf8")).join("\n");
    for (const entry of ALLOWED) expect(texts).toContain(`>${entry}<`);
  });
});
