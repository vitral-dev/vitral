import { expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));

function files(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    return statSync(path).isDirectory() ? files(path) : [path];
  });
}

test("nothing the browser runs can read the model's key or an engine credential", () => {
  // Names of variables, and the shape of a server key (`vtk_` and more) or of a model key (`sk-` and more).
  const forbidden = [/LLM_/, /process\.env/, /import\.meta\.env\.(?!VITE_|MODE\b)/, /VITRAL_(ADMIN_TOKEN|KEY|MASTER_KEY)\b/, /vtk_[A-Za-z0-9]{8,}/, /sk-[A-Za-z0-9]{10,}/];
  for (const file of [...files(join(root, "src")), join(root, "index.html")]) {
    const text = readFileSync(file, "utf8");
    for (const pattern of forbidden) expect({ file, found: pattern.test(text) }).toEqual({ file, found: false });
  }
});

test("the example environment file has no secret in it and no value for the model's key", () => {
  const text = readFileSync(join(root, ".env.example"), "utf8");
  const assigned = text.split("\n").filter((line) => /^[A-Z_]+=/.test(line));
  expect(assigned.every((line) => line.startsWith("VITE_"))).toBe(true);
  expect(assigned.find((line) => line.startsWith("VITE_VITRAL_DEV_TOKEN="))).toBe("VITE_VITRAL_DEV_TOKEN=");
});

test("the page sets the flag that keeps OpenUI's inspect widget (a script from a CDN) from loading", () => {
  // src/no-devtools.ts sets the flag, so it must run before anything that imports @openuidev/react-lang.
  const main = readFileSync(join(root, "src/main.tsx"), "utf8");
  const first = /^\s*import\s[^;]*?["']([^"']+)["'];?/m.exec(main.replace(/^\s*\/\/.*$/gm, ""));
  expect(
    first?.[1],
    "The first import of src/main.tsx must be \"./no-devtools\": it sets the flag that stops OpenUI's inspect widget from loading a script from a CDN. Put the import back at the top.",
  ).toBe("./no-devtools");
  expect(readFileSync(join(root, "src/no-devtools.ts"), "utf8")).toContain('Symbol.for("openui.devtools.autoMount")');

  // The flag is the one @openuidev/react-lang checks before it mounts the widget. A new version may
  // rename it, and then the widget would load from the CDN without anyone noticing.
  const library = readFileSync(join(root, "node_modules/@openuidev/react-lang/dist/index.mjs"), "utf8");
  expect(
    library.includes('Symbol.for("openui.devtools.autoMount")'),
    'node_modules/@openuidev/react-lang/dist/index.mjs no longer contains Symbol.for("openui.devtools.autoMount"). Read what the installed version checks before it mounts its inspect widget, update src/no-devtools.ts to set that, and update this test. Do not ship the version bump until then: the widget loads a script from cdn.jsdelivr.net.',
  ).toBe(true);
});
