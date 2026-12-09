/**
 * Every user-visible string of the shell and the pages comes from the
 * message catalog (`src/i18n`), so a host can translate it. This scan fails
 * on new hard-coded text in JSX: text children, string expressions rendered
 * as children, and string literals in any attribute or component prop except
 * the few that never reach the reader (`className`, `key`, `href`, `data-*`,
 * …). Inside those expressions it follows conditionals, `&&`/`||`/`??`/`+`,
 * template literals, array literals, and call arguments.
 *
 * Not covered: text built in plain TypeScript outside JSX, such as error and
 * notice functions (`setError(...)`, `describeError`, status and validation
 * messages). Review those by hand. The data browser page is out of scope:
 * it has its own catalog.
 */

import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";
import ts from "typescript";

const root = join(import.meta.dir, "..");
const SCANNED = ["src/ui/pages/logs", "src/ui/pages/keys", "src/ui/pages/env", "src/ui/pages/sql-readers", "src/ui/pages/metrics", "src/ui/shell", "src/ui/upsell"];

/**
 * Text that stays as written in every language: values the engine sends
 * and shows as-is (env sources) and quantile names. Keep this list short;
 * anything a reader would translate belongs in the catalog.
 */
const ALLOWED = new Set(["container", "table", "table (overrides container)", "p50", "p90", "p99"]);

/**
 * Attributes whose strings never reach the reader: class names, ids, keys,
 * URLs, form plumbing, and the `aria-*` attributes that hold ids or states.
 * Every other attribute is scanned, including the props of the console's own
 * components (`text`, `hint`, `empty`, `headers`, `items`, …).
 */
const HIDDEN_ATTRIBUTES = new Set([
  "className",
  "id",
  "key",
  "href",
  "src",
  "type",
  "name",
  "role",
  "htmlFor",
  "scope",
  "autoComplete",
  "autoCorrect",
  "autoCapitalize",
  "inputMode",
  "value",
  "defaultValue",
  "method",
  "target",
  "rel",
  "lang",
  "dir",
  // The catalog key of `SectionMessages`, not text.
  "section",
  "aria-controls",
  "aria-describedby",
  "aria-labelledby",
  "aria-owns",
  "aria-activedescendant",
  "aria-errormessage",
  "aria-details",
  "aria-flowto",
  "aria-live",
  "aria-relevant",
  "aria-current",
  "aria-haspopup",
  "aria-autocomplete",
  "aria-orientation",
  "aria-sort",
  "aria-invalid",
  "aria-pressed",
  "aria-checked",
  "aria-expanded",
  "aria-selected",
  "aria-hidden",
  "aria-busy",
  "aria-disabled",
  "aria-readonly",
  "aria-required",
  "aria-multiline",
  "aria-multiselectable",
  "aria-modal",
  "aria-atomic",
]);

function isVisibleAttribute(name: string): boolean {
  return !HIDDEN_ATTRIBUTES.has(name) && !name.startsWith("data-");
}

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
  if (ts.isArrayLiteralExpression(node)) return node.elements.flatMap((element) => (ts.isSpreadElement(element) ? literalTexts(element.expression) : literalTexts(element)));
  if (ts.isCallExpression(node)) return node.arguments.flatMap((argument) => (ts.isSpreadElement(argument) ? [] : literalTexts(argument)));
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
    } else if (ts.isJsxAttribute(node) && isVisibleAttribute(node.name.getText(sourceFile)) && node.initializer) {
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
  test("the scan covers the shell, the five pages, and the Vitral Cloud links", () => {
    for (const dir of SCANNED) expect(files.some((file) => file.startsWith(join(root, dir)))).toBe(true);
    expect(files.some((file) => file.includes("data-browser"))).toBe(false);
  });

  test("the scanner finds hard-coded text in children, attributes, and component props", () => {
    const sample = `
      export function Sample({ on, n }: { on: boolean; n: number }) {
        return (
          <div title="Tooltip text" data-kind="plain-data" className="vc-sample" id="sample">
            Plain text
            <span aria-label={\`Label \${n}\`} aria-describedby="sample-help">{on ? "Yes" : "No"}</span>
            <input placeholder="type here" type="text" name="query" autoComplete="off" />
            {on && "Shown"}
            {n} — 100
            <EmptyState text="Nothing here" />
            <KeyTable empty={on ? "No keys" : undefined} headers={["Name", ["Nested"], ...["Spread"]]} />
            <Stats items={[["Pending", n]]} />
            <p>{format("Saved {name}", { name })}</p>
            <a href="/logs" key="logs" role="link">{m.title}</a>
          </div>
        );
      }`;
    expect(scanSource("sample.tsx", sample).map((hit) => hit.text)).toEqual([
      "Tooltip text",
      "Plain text",
      "Label",
      "Yes",
      "No",
      "type here",
      "Shown",
      "Nothing here",
      "No keys",
      "Name",
      "Nested",
      "Spread",
      "Pending",
      "Saved {name}",
    ]);
  });

  test("the scanner does not read strings outside JSX", () => {
    const sample = `
      function describe(): string {
        return "Built in plain TypeScript";
      }
      export const Sample = () => <p>{describe()}</p>;`;
    expect(scanSource("sample.tsx", sample)).toEqual([]);
  });

  test("no hard-coded user-visible strings in the shell, the pages, and the Vitral Cloud links", () => {
    const hits = files.flatMap((file) => scanSource(relative(root, file), readFileSync(file, "utf8")));
    expect(hits.map((hit) => `${hit.file}:${hit.line}: ${hit.text}`)).toEqual([]);
  });

  test("every allowlist entry is still used", () => {
    const texts = files.map((file) => readFileSync(file, "utf8")).join("\n");
    for (const entry of ALLOWED) expect(texts).toContain(`>${entry}<`);
  });
});
