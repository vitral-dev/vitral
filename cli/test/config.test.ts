import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";

import { DEFAULT_URL, parseArgs, USAGE, UsageError } from "../src/config.ts";
import { VERSION } from "../src/version.ts";

const cwd = "/work/app";
const token = { VITRAL_ADMIN_TOKEN: "admin-token-0123456789" };

function run(argv: string[], env: Record<string, string | undefined> = token) {
  const parsed = parseArgs(argv, env, cwd);
  if (parsed.kind !== "run") throw new Error(`expected run, got ${parsed.kind}`);
  return parsed.config;
}

describe("parseArgs", () => {
  test("defaults resolve from the working directory", () => {
    const config = run(["deploy"]);
    expect(config).toEqual({
      command: "deploy",
      url: DEFAULT_URL,
      token: token.VITRAL_ADMIN_TOKEN,
      scenesDir: "/work/app/scenes",
      generatedDir: "/work/app/generated",
    });
  });

  test("the environment overrides the defaults", () => {
    const config = run(["dev"], {
      ...token,
      VITRAL_URL: "https://dev.example.com:9000/",
      VITRAL_SCENES_DIR: "backend/scenes",
      VITRAL_GENERATED_DIR: "/abs/generated",
    });
    expect(config.url).toBe("https://dev.example.com:9000");
    expect(config.scenesDir).toBe("/work/app/backend/scenes");
    expect(config.generatedDir).toBe("/abs/generated");
  });

  test("flags win over the environment, with = or a separate value", () => {
    const config = run(
      ["codegen", "--url=http://localhost:1234", "--token", "from-flag", "--scenes", "s", "--generated=g"],
      { ...token, VITRAL_URL: "http://ignored:1", VITRAL_SCENES_DIR: "ignored" },
    );
    expect(config.command).toBe("codegen");
    expect(config.url).toBe("http://localhost:1234");
    expect(config.token).toBe("from-flag");
    expect(config.scenesDir).toBe("/work/app/s");
    expect(config.generatedDir).toBe("/work/app/g");
  });

  test("an empty environment variable counts as unset", () => {
    expect(run(["deploy"], { ...token, VITRAL_URL: "", VITRAL_SCENES_DIR: "" }).url).toBe(DEFAULT_URL);
    expect(() => parseArgs(["deploy"], { VITRAL_ADMIN_TOKEN: "" }, cwd)).toThrow(UsageError);
  });

  test("a missing token is a clear error that does not print any token", () => {
    for (const command of ["dev", "deploy", "codegen"]) {
      expect(() => parseArgs([command], {}, cwd)).toThrow(/missing admin token: set VITRAL_ADMIN_TOKEN or pass --token/);
    }
  });

  test("help and version do not need a token", () => {
    expect(parseArgs(["--help"], {}, cwd)).toEqual({ kind: "help" });
    expect(parseArgs(["deploy", "-h"], {}, cwd)).toEqual({ kind: "help" });
    expect(parseArgs(["-V"], {}, cwd)).toEqual({ kind: "version" });
    expect(parseArgs(["--version"], {}, cwd)).toEqual({ kind: "version" });
  });

  test("usage errors", () => {
    expect(() => parseArgs([], token, cwd)).toThrow(/missing command/);
    expect(() => parseArgs(["keys"], token, cwd)).toThrow(/unknown command: keys/);
    expect(() => parseArgs(["deploy", "--force"], token, cwd)).toThrow(/unknown option: --force/);
    expect(() => parseArgs(["deploy", "-x"], token, cwd)).toThrow(/unknown option: -x/);
    expect(() => parseArgs(["deploy", "--url"], token, cwd)).toThrow(/--url needs a value/);
    expect(() => parseArgs(["deploy", "--url="], token, cwd)).toThrow(/--url needs a value/);
    expect(() => parseArgs(["deploy", "extra"], token, cwd)).toThrow(/unexpected argument: extra/);
    expect(() => parseArgs(["deploy", "--url", "ftp://x"], token, cwd)).toThrow(/http:\/\/ or https:\/\//);
    expect(() => parseArgs(["deploy", "--url", "not a url"], token, cwd)).toThrow(/invalid engine URL/);
    expect(() => parseArgs(["deploy", "--url", "http://u:p@x"], token, cwd)).toThrow(/credentials/);
  });

  test("the usage text names the commands and the PATH clash", () => {
    for (const word of ["dev", "deploy", "codegen", "VITRAL_ADMIN_TOKEN", "VITRAL_URL", "node_modules/.bin/vitral"]) {
      expect(USAGE).toContain(word);
    }
  });

  test("the version is 0.0.0 and matches package.json", () => {
    const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")) as { version: string };
    expect(VERSION).toBe("0.0.0");
    expect(pkg.version).toBe(VERSION);
  });
});
