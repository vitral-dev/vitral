// One tool surface, three entry points: the registry, the MCP server, the CLI and the skills must
// say the same thing, and the docs must describe it.
import { describe, expect, test } from "bun:test";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { fullUsage, type Io, main } from "../src/cli.ts";
import { USAGE_HEAD } from "../src/config.ts";
import { commandSpellings, parseToolArgs, toolHelp } from "../src/tools/args.ts";
import { TOOL_NAMES, TOOLS } from "../src/tools/index.ts";
import { Client } from "./mcp-client.ts";

const root = fileURLToPath(new URL("../..", import.meta.url));
const read = (path: string) => readFileSync(join(root, path), "utf8");

/** The tool commands `vitral --help` lists: the lines between the two headings. */
function helpCommands(): string[] {
  const text = fullUsage();
  const start = text.indexOf("Engine tools");
  const end = text.indexOf("Options of dev, deploy and codegen");
  return text
    .slice(start, end)
    .split("\n")
    .slice(1)
    .filter((line) => line.startsWith("  "))
    .map((line) => line.trim().split(/ {2,}/)[0]!.replace(/ [<[][^ ]*$/g, "").replace(/ [<[][^ ]*$/g, "").trim());
}

describe("the registry", () => {
  test("tool names are unique identifiers and every tool is described", () => {
    expect(new Set(TOOL_NAMES).size).toBe(TOOLS.length);
    for (const tool of TOOLS) {
      expect(tool.name).toMatch(/^[a-z][a-z0-9_]*$/);
      expect(tool.title.length).toBeGreaterThan(5);
      expect(tool.description.length).toBeGreaterThan(40);
      expect(typeof tool.handler).toBe("function");
      expect(typeof tool.format).toBe("function");
      expect(typeof tool.safety.mutates).toBe("boolean");
      expect(typeof tool.safety.readsData).toBe("boolean");
    }
  });

  test("a tool's CLI command follows its name (env_get is `env get`)", () => {
    for (const tool of TOOLS) expect(tool.cli.command).toBe(tool.name.replace("_", " "));
  });

  test("a tool that writes says so in its description", () => {
    for (const tool of TOOLS.filter((t) => t.safety.mutates)) expect(tool.description).toMatch(/CHANGES|changes/);
  });

  test("a tool that can return application data names the flags that govern it", () => {
    for (const tool of TOOLS.filter((t) => t.safety.readsData)) {
      expect(tool.description).toContain("--allow-remote-data");
      expect(tool.description).toContain("--dangerously-allow-remote-engine");
    }
  });
});

describe("the three entry points", () => {
  test("the MCP tool list is the registry", async () => {
    const client = new Client();
    await client.start();
    const names = (await client.tools()).map((t) => t.name);
    await client.close();
    expect(names).toEqual([...TOOL_NAMES]);
  });

  test("the CLI subcommands are the registry's commands, plus `mcp start`", () => {
    expect(helpCommands().sort()).toEqual([...TOOLS.map((t) => t.cli.command), "mcp start"].sort());
  });

  test("every tool is reachable as a CLI command and has help of its own", () => {
    for (const tool of TOOLS) {
      for (const spelling of commandSpellings(tool)) {
        const help = parseToolArgs([...spelling.split(" "), "--help"], {});
        expect(help?.kind).toBe("help");
        if (help?.kind === "help") expect(help.text).toContain(`Usage: vitral ${tool.cli.command}`);
      }
      expect(toolHelp(tool)).toContain(tool.description);
    }
  });

  test("the CLI and the MCP server name no tool: they only read the registry", () => {
    for (const file of ["cli/src/cli.ts", "cli/src/mcp.ts"]) {
      const source = read(file);
      for (const name of TOOL_NAMES) expect(source).not.toContain(`"${name}"`);
      expect(source).not.toMatch(/\bcase "(status|tables|data|query|functions|run|logs|metrics|env)"/);
    }
    // The only registerTool call is the loop over TOOLS.
    const mcp = read("cli/src/mcp.ts");
    expect(mcp.match(/registerTool\(/g)).toHaveLength(1);
    expect(mcp).toContain("for (const tool of TOOLS)");
  });

  test("the safety decision is made in one place", () => {
    for (const file of ["cli/src/cli.ts", "cli/src/mcp.ts", "cli/src/tools/args.ts"]) {
      const source = read(file);
      expect(source).not.toContain("isLocalUrl");
      expect(source).not.toContain("dangerouslyAllowRemoteEngine ?");
    }
    const callers = readdirSync(join(root, "cli/src/tools"))
      .filter((f) => f.endsWith(".ts") && f !== "safety.ts" && f !== "index.ts")
      .filter((f) => /\bauthorize\(/.test(read(`cli/src/tools/${f}`)));
    expect(callers).toEqual([]);
  });
});

describe("skills", () => {
  const skillsDir = join(root, "skills");
  const skills = existsSync(skillsDir) ? readdirSync(skillsDir, { withFileTypes: true }).filter((e) => e.isDirectory()) : [];
  const texts = skills.map((d) => ({ name: d.name, text: read(`skills/${d.name}/SKILL.md`) }));

  test("the five workflows are there, one directory each", () => {
    expect(skills.map((d) => d.name).sort()).toEqual([
      "vitral-browse-data",
      "vitral-inspect-schema",
      "vitral-logs-metrics",
      "vitral-manage-env",
      "vitral-run-function",
    ]);
    expect(existsSync(join(skillsDir, "README.md"))).toBe(true);
  });

  test("each SKILL.md has YAML frontmatter with the directory's name and a description", () => {
    for (const { name, text } of texts) {
      const match = /^---\n([\s\S]*?)\n---\n/.exec(text);
      expect(match).not.toBeNull();
      const front = match![1]!;
      expect(front).toMatch(new RegExp(`^name: ${name}$`, "m"));
      const description = /^description: (.+)$/m.exec(front)?.[1] ?? "";
      expect(description.length).toBeGreaterThan(60);
      expect(description.length).toBeLessThan(1024);
      expect(front.split("\n").filter((l) => !l.startsWith("name:") && !l.startsWith("description:"))).toEqual([]);
    }
  });

  test("every tool has a skill that references its CLI command", () => {
    for (const tool of TOOLS) {
      const owners = texts.filter(({ text }) => new RegExp(`vitral ${tool.cli.command}(?![a-z_-])`).test(text));
      expect({ tool: tool.name, skills: owners.length > 0 }).toEqual({ tool: tool.name, skills: true });
    }
  });

  test("the commands the skills show exist, and take the flags shown", () => {
    for (const { name, text } of texts) {
      for (const block of text.matchAll(/^\s*(?:printf [^|]*\| )?(vitral [^\n#]+)$/gm)) {
        const line = block[1]!.trim().replace(/\\$/, "");
        const words = line.split(/\s+/).slice(1);
        // Quoted arguments become one word: good enough for the shapes used here.
        const argv = [...line.slice("vitral ".length).matchAll(/'[^']*'|"[^"]*"|\S+/g)].map((m) => m[0].replace(/^['"]|['"]$/g, ""));
        if (words[0] === "--help" || words[0] === "--version") continue;
        // Placeholders like <table> stand for a word.
        const filled = argv.map((a) => a.replace(/<[^>]+>/g, "x"));
        let parsed;
        try {
          parsed = parseToolArgs(filled, {});
        } catch (err) {
          throw new Error(`${name}: \`${line}\` does not parse: ${(err as Error).message}`);
        }
        expect({ skill: name, line, kind: parsed?.kind }).toEqual({ skill: name, line, kind: "tool" });
      }
    }
  });

  test("skills ask for --json, state the safety defaults, and never print or pass a token", () => {
    for (const { name, text } of texts) {
      expect(text).toContain("--json");
      expect(text).toContain("## Safety defaults");
      expect(text).toContain("--dangerously-allow-remote-engine");
      const flat = text.replace(/\s+/g, " ");
      expect(flat).toMatch(/Never pass (a token|them)/);
      expect(flat).toMatch(/never print or echo/);
      // The only place a token flag or an environment dump may appear is a prohibition.
      for (const line of text.split("\n")) {
        if (/--token|--key |--metrics-token/.test(line)) expect({ name, line }).toEqual({ name, line: expect.stringMatching(/[Nn]ever/) });
        expect(line).not.toMatch(/echo \$VITRAL|printenv|\benv \| |cat \.env|VITRAL_[A-Z_]+=\S/);
      }
    }
    const data = texts.find((t) => t.name === "vitral-browse-data")!.text;
    expect(data).toContain("--allow-remote-data");
    const envSkill = texts.find((t) => t.name === "vitral-manage-env")!.text;
    expect(envSkill).toContain("MASKED");
    expect(envSkill).toContain("--reveal-env-values");
  });

  test("the skills README says how to register the MCP server from this repository", () => {
    const readme = read("skills/README.md");
    expect(readme).toContain("mcpServers");
    expect(readme).toContain("cli/dist/vitral.js");
    expect(readme).toContain('"mcp", "start"');
    expect(readme).not.toMatch(/npm install @vitral-dev|npx @vitral-dev|npx vitral mcp/);
  });
});

// The package is on npm as `@vitral-dev/cli`: a project install (`npm i -D @vitral-dev/cli`) and
// `npx -y @vitral-dev/cli` are the instructions. What a text must not give is the unscoped `vitral`
// (a different, third-party package) or a global install, which can shadow the engine binary.
const NPM_INSTALL = /npm (?:install|i|add) (?:-g|--global) @vitral-dev\/cli|\b(?:npx|bunx) (?:-{1,2}[\w-]+ )*vitral\b(?: [\w-]+)?|npm (?:install|i|add) (?:-g |--global )?vitral\b/g;
const WARNING = /\b(do not|don't|never)\b/i;

/**
 * The wrong npm commands a text gives as instructions (unscoped `vitral`, global install). A command that follows "do not", "don't" or
 * "never" in the same line and sentence is a warning against it, not an instruction, and is ignored.
 */
function npmInstallClaims(text: string): string[] {
  const claims: string[] = [];
  for (const line of text.split("\n")) {
    for (const sentence of line.split(/(?<=[.!?])\s+/)) {
      for (const match of sentence.matchAll(NPM_INSTALL)) {
        if (!WARNING.test(sentence.slice(0, match.index))) claims.push(match[0]);
      }
    }
  }
  return claims;
}

describe("docs", () => {
  const docs = [
    { file: "cli/README.md", text: read("cli/README.md") },
    { file: "docs/cli.md", text: read("docs/cli.md") },
  ];

  test("both documents list every tool command, the MCP server and every safety flag", () => {
    for (const { file, text } of docs) {
      for (const tool of TOOLS) expect({ file, command: tool.cli.command, found: text.includes(`vitral ${tool.cli.command}`) }).toEqual({ file, command: tool.cli.command, found: true });
      for (const word of ["vitral mcp start", "--dangerously-allow-remote-engine", "--allow-remote-data", "--reveal-env-values", "--disable-tools", "VITRAL_METRICS_TOKEN", "VITRAL_KEY"]) {
        expect({ file, word, found: text.includes(word) }).toEqual({ file, word, found: true });
      }
    }
  });

  test("they describe `logs --follow`: a terminal mode with no short flag, refused over MCP, never 'no --follow'", () => {
    const skill = read("skills/vitral-logs-metrics/SKILL.md");
    for (const { file, text } of [...docs, { file: "skills/vitral-logs-metrics/SKILL.md", text: skill }]) {
      const flat = text.replace(/\s+/g, " ");
      expect({ file, says: flat.includes("--follow") }).toEqual({ file, says: true });
      expect({ file, stale: /no `?--follow`?|has no `--follow`|There is no `--follow`/i.test(flat) }).toEqual({ file, stale: false });
      expect({ file, short: flat.includes("`-f` is `--function`") }).toEqual({ file, short: true });
    }
    for (const { file, text } of [docs[0]!, docs[1]!]) {
      expect({ file, mcp: /refuse/.test(text) && /MCP/.test(text) }).toEqual({ file, mcp: true });
    }
    expect(skill).toContain("refuses `follow: true`");
  });

  test("they say the two `vitral` programs are different, and name the unset alias", () => {
    for (const { text } of docs) {
      expect(text).toMatch(/operations CLI/);
      expect(text).toContain("vitral env unset");
    }
  });

  test("they never tell people to use the unscoped `vitral` on npm or a global install", () => {
    for (const { file, text } of [...docs, { file: "README.md", text: read("README.md") }, { file: "skills/README.md", text: read("skills/README.md") }]) {
      expect({ file, bad: npmInstallClaims(text) }).toEqual({ file, bad: [] });
    }
  });

  test("a warning against the unscoped package passes, a plain instruction fails", () => {
    const warning = "Use the scoped name; do not `npm install vitral` or `npx vitral mcp`.";
    expect(npmInstallClaims(warning)).toEqual([]);
    expect(npmInstallClaims("Don't run npx vitral here.\nNever use bunx vitral mcp.")).toEqual([]);
    // The scoped package, installed in a project or run once, is what the docs ask for.
    expect(npmInstallClaims("Install it with `npm install @vitral-dev/cli` or `npm i -D @vitral-dev/cli`.")).toEqual([]);
    expect(npmInstallClaims("Run `npx -y @vitral-dev/cli dev` or `bunx @vitral-dev/cli mcp start`.")).toEqual([]);
    // The unscoped `vitral` is someone else's package.
    expect(npmInstallClaims("Install it with `npm install vitral`.")).toEqual(["npm install vitral"]);
    expect(npmInstallClaims("Install it with `npm i -D @vitral-dev/cli`, then `npm i -g vitral`.")).toEqual(["npm i -g vitral"]);
    // The warning covers its own sentence only: a later sentence is an instruction again.
    expect(npmInstallClaims("Do not use npm. Run `npx vitral mcp` to start.")).toEqual(["npx vitral mcp"]);
    // Any `npx vitral` / `bunx vitral` form is a claim, not just `mcp`.
    expect(npmInstallClaims("Run `npx vitral doctor`.")).toEqual(["npx vitral doctor"]);
    expect(npmInstallClaims("Run `bunx -y vitral` first.")).toEqual(["bunx -y vitral"]);
    expect(npmInstallClaims("Never run bunx vitral env list.")).toEqual([]);
    // A global install of the scoped package can shadow the engine binary.
    expect(npmInstallClaims("Run `npm i -g @vitral-dev/cli`.")).toEqual(["npm i -g @vitral-dev/cli"]);
    expect(npmInstallClaims(`${warning}\nnpm i -g @vitral-dev/cli`)).toEqual(["npm i -g @vitral-dev/cli"]);
  });
});

describe("the identity check the docs give", () => {
  // The docs tell the reader to tell the developer CLI from the engine's own `vitral` binary by what
  // `vitral --help` prints. The phrase is on the third line, after the usage line, so "starts with"
  // would be false: the docs say "prints", and this pins both the phrase and that wording.
  const PHRASE = "Developer CLI for Vitral";
  const CLAIM = `\`vitral --help\` prints "${PHRASE}"`;
  const DOCS = ["cli/README.md", "skills/README.md", "skills/vitral-manage-env/SKILL.md", "skills/vitral-inspect-schema/SKILL.md"];

  test("`vitral --help` prints the phrase, but does not start with it", async () => {
    let out = "";
    const code = await main(["--help"], { stdout: { write: (s: string) => ((out += s), true) }, stderr: { write: () => true }, env: {}, cwd: "/tmp" } as unknown as Io);
    expect(code).toBe(0);
    expect(out).toBe(fullUsage());
    expect(out).toContain(PHRASE);
    expect(out.startsWith(PHRASE)).toBe(false);
    expect(out.split("\n")[0]).toBe("Usage: vitral <command> [options]");
    expect(USAGE_HEAD).toContain(PHRASE);
  });

  test("every doc that gives the check says it with the agreed wording, never 'starts with'", () => {
    for (const path of DOCS) {
      const text = read(path);
      expect(text, path).toContain(CLAIM);
      expect(text, path).not.toMatch(/--help`? starts with/);
    }
    // No other doc or skill gives the check in the false form.
    for (const path of ["cli/README.md", "README.md", ...skillFiles()]) {
      if (existsSync(join(root, path))) expect(read(path), path).not.toMatch(/vitral --help`? starts with/);
    }
  });
});

function skillFiles(): string[] {
  return readdirSync(join(root, "skills"), { withFileTypes: true }).flatMap((e) =>
    e.isDirectory() ? [`skills/${e.name}/SKILL.md`] : e.name.endsWith(".md") ? [`skills/${e.name}`] : [],
  );
}
