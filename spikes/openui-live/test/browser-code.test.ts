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
