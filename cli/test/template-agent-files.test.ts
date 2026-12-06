// Keeps the agent files of templates/scenes-repo honest: the paths they name exist, the skill has
// its frontmatter, the MCP files hold no token, and every `vitral <command>` they show is a real
// command of the developer CLI. The command list comes from the CLI's own sources (COMMANDS and
// the tool registry), not from a copy here.
import { describe, expect, test } from "bun:test";
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { COMMANDS } from "../src/config.ts";
import { commandSpellings } from "../src/tools/args.ts";
import { TOOLS } from "../src/tools/index.ts";
import { isLocalUrl } from "../src/tools/locality.ts";

// @ts-expect-error a plain .mjs file of the template, with no declarations
import { CREDENTIAL_VARS } from "../../templates/scenes-repo/scripts/check-secrets.mjs";

const repo = fileURLToPath(new URL("../..", import.meta.url));
const template = join(repo, "templates/scenes-repo");
const cliVersion = (JSON.parse(readFileSync(join(repo, "cli/package.json"), "utf8")) as { version: string }).version;
const read = (path: string) => readFileSync(join(template, path), "utf8");

/** Files whose references are checked, relative to the template root. */
const TEXTS = [
  "AGENTS.md",
  "CLAUDE.md",
  "README.md",
  ".agents/skills/vitral-db/SKILL.md",
  ".agents/skills/vitral-tenant-review/SKILL.md",
  ".cursor/rules/vitral.mdc",
  "web/README.md",
];
const SKILLS = ["vitral-db", "vitral-tenant-review"];
const SCRIPTS = ["scripts/check-secrets.mjs", "scripts/neighbor-test.mjs"];
const WORKFLOW = ".github/workflows/check.yml";

/** Named in the texts but not expected to exist in the template. */
const MISSING_OK = [
  "generated/", // written by `deploy`, `dev` and `codegen`; gitignored
  "auth.config.json", // lives in the engine's scenes directory, not in this repo
  "scenes/orgs/orgs.ts", // a file of the engine repository, named as the replacement for members.ts
  "templates/crm", // a template of the engine repository; the texts give its public URL (template-crm.test.ts checks it)
  // The CRM template's scene, copied into the scenes folder by the developer. Allowed only in a
  // paragraph that gives the template's public URL; the test "names scenes/crm.ts only ..." checks that.
  "scenes/crm.ts",
  // The same for the booking template (checked by "names scenes/booking.ts only ...").
  "templates/booking",
  "scenes/booking.ts",
  // Files of the engine repository that the front end's texts point at (the next test checks they exist there).
  ...["scripts/dev-identity.ts", "client/vitral.ts", "client/react.tsx", "client/http.ts", "client/LICENSE"],
  "scenes/vitral.d.ts", // the editor types of the engine repository (the next test checks the file there)
  "target/release/vitral", // the engine binary built from the engine repository
  "./data/files", // where an engine started from source puts uploaded files, relative to where it runs
  ".vitral-dev/", // git ignores it; the development identity script writes it
  "dist/", // the front end's build output; git ignores it
  "web/.env.local", // made by the developer from web/.env.example; git ignores it
];

// ---- helpers (exercised on bad input below) ---------------------------------------------------

const FENCE = /^```[^\n]*\n[\s\S]*?^```[ \t]*$/gm;

export function splitFences(text: string): { prose: string; fences: string[] } {
  const fences = [...text.matchAll(FENCE)].map((m) => m[0]);
  return { prose: text.replace(FENCE, ""), fences };
}

/** Markdown link targets and inline-code spans that look like relative paths (outside code fences). */
export function referencedPaths(text: string): { links: string[]; spans: string[] } {
  const { prose } = splitFences(text);
  const links = [...prose.matchAll(/\]\(([^)\s]+)\)/g)]
    .map((m) => m[1]!)
    .filter((t) => !/^([a-z][a-z0-9+.-]*:|#)/i.test(t))
    .map((t) => t.replace(/#.*$/, ""))
    .filter((t) => t !== "");
  const spans = [...prose.matchAll(/`([^`\n]+)`/g)]
    .map((m) => m[1]!.trim())
    .filter((s) => /^[A-Za-z0-9_.][A-Za-z0-9_./-]*$/.test(s))
    .filter((s) => s.includes("/") || /\.(ts|md|mdc|json|ya?ml|sh)$/.test(s));
  return { links, spans };
}

export function missingPaths(text: string, fromDir: string, root: string, allowed: readonly string[] = MISSING_OK): string[] {
  const { links, spans } = referencedPaths(text);
  const missing: string[] = [];
  for (const target of links) {
    if (allowed.some((a) => target.startsWith(a))) continue;
    if (!existsSync(resolve(fromDir, target))) missing.push(target);
  }
  for (const span of spans) {
    if (allowed.some((a) => span.startsWith(a))) continue;
    if (!existsSync(resolve(root, span)) && !existsSync(resolve(fromDir, span))) missing.push(span);
  }
  return missing;
}

/** The text between the `---` lines at the top, as `key: value` pairs; `>` folds the lines under it. */
export function frontmatter(text: string): Record<string, string> | null {
  const m = /^---\n([\s\S]*?)\n---\n/.exec(text);
  if (m === null) return null;
  const out: Record<string, string> = {};
  let key: string | null = null;
  for (const line of m[1]!.split("\n")) {
    const kv = /^([A-Za-z][\w-]*):\s*(.*)$/.exec(line);
    if (kv !== null) {
      key = kv[1]!;
      out[key] = kv[2] === ">" ? "" : kv[2]!;
    } else if (key !== null && /^\s+\S/.test(line)) {
      out[key] = `${out[key]} ${line.trim()}`.trim();
    }
  }
  return out;
}

/**
 * What follows `vitral` or `@vitral-dev/cli` in code: the command words that can be checked.
 * `vitral` counts where a command starts (line start, after `;`, `&&`, `|`, or a `.bin/` path);
 * `@vitral-dev/cli` counts anywhere. A database or container called vitral is not a command, and
 * `docker exec <container> vitral ...` runs the engine's binary, which `engineCommands` checks instead.
 */
export function vitralCommands(text: string): Array<{ first: string; second: string | undefined }> {
  const { prose, fences } = splitFences(text);
  const code = [...fences.map((f) => f.split("\n").slice(1, -1).join("\n")), ...[...prose.matchAll(/`([^`\n]+)`/g)].map((m) => m[1]!)];
  const words = String.raw`\s+([a-z][a-z-]*)(?![\w-])(?:\s+([a-z][a-z-]*)(?![\w-]))?`;
  const start = String.raw`(?:^|[;&|(]\s*|\.bin/)vitral`;
  const re = new RegExp(String.raw`(?:${start}|@vitral-dev/cli(?:@[\w.-]+)?)${words}`, "gm");
  const out: Array<{ first: string; second: string | undefined }> = [];
  for (const block of code) {
    for (const m of block.matchAll(re)) out.push({ first: m[1]!, second: m[2] });
  }
  return out;
}

/**
 * The words after `exec <container> vitral` or `target/release/vitral` in code: commands of the engine
 * binary (the image's, or one built from source), not of the developer CLI.
 */
export function engineCommands(text: string): string[] {
  const { prose, fences } = splitFences(text);
  const code = [...fences, ...[...prose.matchAll(/`([^`\n]+)`/g)].map((m) => m[1]!)];
  return code.flatMap((block) =>
    [...block.matchAll(/(?:\bexec \S+ |target\/release\/)vitral\s+([a-z][a-z-]*)(?![\w-])(?:\s+([a-z][a-z-]*)(?![\w-]))?/g)].map((m) =>
      // Only `keys` and `admin-keys` have a second word worth checking (`create`, `list`, ...).
      m[2] !== undefined && SUB_COMMANDS.includes(m[1]!) ? `${m[1]} ${m[2]}` : m[1]!,
    ),
  );
}

const SUB_COMMANDS = ["keys", "admin-keys"];

/** The words of the `Some("word") =>` arms inside `async fn <fn>_cmd` of src/main.rs: the sub-subcommands. */
export function engineSubSubcommands(mainRs: string, command: string): Set<string> {
  const name = `${command.replace(/-/g, "_")}_cmd`;
  const start = mainRs.search(new RegExp(String.raw`^(?:async )?fn ${name}\b`, "m"));
  if (start < 0) return new Set();
  const rest = mainRs.slice(start + 1);
  const end = rest.search(/^(?:pub )?(?:async )?fn /m);
  const body = end < 0 ? rest : rest.slice(0, end);
  return new Set([...body.matchAll(/^\s*Some\("([a-z][a-z-]*)"\)\s*=>/gm)].map((m) => m[1]!));
}

/** The top-level subcommands of the engine binary, from the `Some("name") =>` arms of src/main.rs. */
export function engineSubcommands(mainRs: string): Set<string> {
  return new Set([...mainRs.matchAll(/^\s*Some\("([a-z][a-z-]*)"\)\s*=>/gm)].map((m) => m[1]!));
}

/**
 * Bare command words in lists: the backticked `word` or `word word` items in a `## Commands` section
 * and in the sentence that starts with "The CLI also has", wherever it sits. Returns the ones that
 * are not CLI commands.
 */
export function unknownBareWords(text: string, known = cliCommands()): string[] {
  const { prose } = splitFences(text);
  const section = /^## Commands\n([\s\S]*?)(?=^## |(?![\s\S]))/m.exec(prose)?.[1] ?? "";
  // From "The CLI also has" to the end of the sentence: a period followed by a space or the end.
  const paragraphs = [...prose.matchAll(/The CLI also has[\s\S]*?\.(?=\s|$)/g)].map((m) => m[0]);
  const bad: string[] = [];
  for (const block of [section, ...paragraphs]) {
    for (const m of block.matchAll(/`([a-z][a-z-]*(?: [a-z][a-z-]*)?)`/g)) {
      const [first, second] = m[1]!.split(" ") as [string, string | undefined];
      if (first === "npx") continue;
      const seconds = known.get(first);
      if (seconds === undefined) bad.push(m[1]!);
      else if (seconds.size > 0 && second !== undefined && !seconds.has(second)) bad.push(m[1]!);
    }
  }
  return bad;
}

/** The backticked names in the parenthesis after "MCP tools" ("the same tools are MCP tools (`status`, ...)"). */
export function mcpToolNames(text: string): string[] {
  const { prose } = splitFences(text);
  const list = /MCP tools \(([^)]*)\)/.exec(prose)?.[1] ?? "";
  return [...list.matchAll(/`([^`]+)`/g)].map((m) => m[1]!);
}

/** The commands of the developer CLI, from its sources: `dev`, `deploy`, `codegen`, every tool's spellings, `mcp start`. */
export function cliCommands(): Map<string, Set<string>> {
  const map = new Map<string, Set<string>>();
  const add = (spelling: string) => {
    const [first, ...rest] = spelling.split(" ");
    const seconds = map.get(first!) ?? new Set<string>();
    if (rest.length > 0) seconds.add(rest.join(" "));
    map.set(first!, seconds);
  };
  for (const c of COMMANDS) add(c);
  for (const tool of TOOLS) for (const s of commandSpellings(tool)) add(s);
  add("mcp start");
  return map;
}

export function unknownCommands(text: string, known = cliCommands()): string[] {
  const bad: string[] = [];
  for (const { first, second } of vitralCommands(text)) {
    const seconds = known.get(first);
    if (seconds === undefined) bad.push(first);
    else if (seconds.size > 0 && second !== undefined && !seconds.has(second)) bad.push(`${first} ${second}`);
  }
  return bad;
}

const TOKEN_PATTERNS: Array<[string, RegExp]> = [
  ["server key (vtk_)", /\bvtk_[A-Za-z0-9]/],
  ["data-browser key (vak_)", /\bvak_[A-Za-z0-9]/],
  ["long hex string", /\b[0-9a-fA-F]{32,}\b/],
  ["long base64-like string", /[A-Za-z0-9+/_-]{40,}={0,2}/],
];

/**
 * What in `text` looks like a literal credential. URLs and repo paths are skipped, since either can be long:
 * a path is a whole word (delimited by whitespace, quotes, backticks, brackets or commas) of lowercase
 * directory names and a file name with a known extension, so a base64 secret that contains `/` is kept.
 */
export function tokenLike(text: string): string[] {
  const path = /(?<![^\s`'"(\[,])(?:\.?[a-z][a-z0-9-]*\/)+[A-Za-z][A-Za-z0-9._-]*\.(?:md|mdc|ts|mjs|json|yml|yaml|sh)(?![^\s`'")\],.:;])/g;
  const noUrls = text.replace(/https?:\/\/\S+/g, "").replace(path, "");
  return TOKEN_PATTERNS.filter(([, re]) => re.test(noUrls)).map(([name]) => name);
}

function filesUnder(dir: string): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(dir)) {
    if (entry === "node_modules" || entry === "dist") continue; // installed or built by the front end, not part of the template
    const path = join(dir, entry);
    if (statSync(path).isDirectory()) out.push(...filesUnder(path));
    else out.push(path);
  }
  return out;
}

// ---- the template -----------------------------------------------------------------------------

describe("templates/scenes-repo agent files", () => {
  test("every file the task needs is there", () => {
    for (const f of [...TEXTS, ...SCRIPTS, WORKFLOW, ".mcp.json", ".cursor/mcp.json", ".gitignore", "scenes/hello.ts", "scenes/members.ts"]) {
      expect({ file: f, exists: existsSync(join(template, f)) }).toEqual({ file: f, exists: true });
    }
  });

  test("the paths the texts name exist in the template", () => {
    for (const file of TEXTS) {
      const text = read(file);
      const imports = file === "CLAUDE.md" ? [...text.matchAll(/^@(\S+)$/gm)].map((m) => m[1]!) : [];
      const missing = [
        ...missingPaths(text, dirname(join(template, file)), template),
        ...imports.filter((i) => !existsSync(join(template, i))),
      ];
      expect({ file, missing }).toEqual({ file, missing: [] });
    }
  });

  test("the engine files the texts name exist in the engine repository", () => {
    expect(existsSync(join(repo, "scenes/orgs/orgs.ts"))).toBe(true);
    for (const f of ["scripts/dev-identity.ts", "client/vitral.ts", "client/react.tsx", "client/http.ts", "client/LICENSE", "scenes/vitral.d.ts"]) {
      expect({ f, exists: existsSync(join(repo, f)) }).toEqual({ f, exists: true });
    }
  });

  test("scenes/crm.ts is named only in a paragraph or list item that has the CRM template's public URL, and the file exists in the engine repository", () => {
    expect(existsSync(join(repo, "templates/crm/scenes/crm.ts"))).toBe(true);
    for (const file of TEXTS) {
      for (const paragraph of read(file).split(/\n\s*\n|\n(?=\s*(?:[-*]|\d+\.)\s)/).filter((p) => p.includes("scenes/crm.ts"))) {
        expect({ file, url: paragraph.includes("https://github.com/vitral-dev/vitral/tree/main/templates/crm") }).toEqual({ file, url: true });
      }
    }
  });

  test("scenes/booking.ts is named only in a paragraph or list item that has the booking template's public URL, and the file exists in the engine repository", () => {
    expect(existsSync(join(repo, "templates/booking/scenes/booking.ts"))).toBe(true);
    for (const file of TEXTS) {
      for (const paragraph of read(file).split(/\n\s*\n|\n(?=\s*(?:[-*]|\d+\.)\s)/).filter((p) => p.includes("scenes/booking.ts"))) {
        expect({ file, url: paragraph.includes("https://github.com/vitral-dev/vitral/tree/main/templates/booking") }).toEqual({ file, url: true });
      }
    }
  });

  test("CLAUDE.md imports AGENTS.md", () => {
    expect(read("CLAUDE.md").trim()).toBe("@AGENTS.md");
  });

  test("each skill has a name and a description, and the name is its folder", () => {
    for (const name of SKILLS) {
      const fm = frontmatter(read(`.agents/skills/${name}/SKILL.md`));
      expect({ name, frontmatter: fm !== null }).toEqual({ name, frontmatter: true });
      expect(fm!.name).toBe(name);
      expect((fm!.description ?? "").length).toBeGreaterThan(40);
      expect(Object.keys(fm!).sort()).toEqual(["description", "name"]);
    }
  });

  test("the Cursor rule has description, globs and alwaysApply", () => {
    const fm = frontmatter(read(".cursor/rules/vitral.mdc"));
    expect(fm).not.toBeNull();
    expect((fm!.description ?? "").length).toBeGreaterThan(10);
    expect(fm!.globs).toBe("scenes/**/*.ts");
    expect(fm!.alwaysApply).toBe("false");
  });

  test("every `vitral <command>` the texts show is a command of the developer CLI", () => {
    const known = cliCommands();
    expect(known.has("deploy") && known.has("run") && known.has("mcp")).toBe(true);
    for (const file of TEXTS) {
      expect({ file, unknown: unknownCommands(read(file), known) }).toEqual({ file, unknown: [] });
    }
    // Bare words in the command lists (`tables`, `keys list`, ...) are checked too.
    for (const file of ["AGENTS.md", ".agents/skills/vitral-db/SKILL.md", ".agents/skills/vitral-tenant-review/SKILL.md"]) {
      expect({ file, unknown: unknownBareWords(read(file), known) }).toEqual({ file, unknown: [] });
    }
    // `docker exec <container> vitral <command>` is the engine's binary: checked against src/main.rs.
    const mainRs = readFileSync(join(repo, "src/main.rs"), "utf8");
    const engine = engineSubcommands(mainRs);
    expect(engine.has("keys") && engine.has("codegen")).toBe(true);
    const keysSub = engineSubSubcommands(mainRs, "keys");
    expect(keysSub.has("create") && keysSub.has("list")).toBe(true);
    const adminKeysSub = engineSubSubcommands(mainRs, "admin-keys");
    for (const file of TEXTS) {
      const bad = engineCommands(read(file)).filter((c) => {
        const [first, second] = c.split(" ") as [string, string | undefined];
        if (!engine.has(first)) return true;
        if (second === undefined) return false;
        return !(first === "keys" ? keysSub : adminKeysSub).has(second);
      });
      expect({ file, notEngineCommands: bad }).toEqual({ file, notEngineCommands: [] });
    }
    // The MCP tool names the skill lists are tools of the registry.
    const toolNames = TOOLS.map((t) => t.name);
    const listed = mcpToolNames(read(".agents/skills/vitral-db/SKILL.md"));
    expect(listed.length).toBeGreaterThan(3);
    expect({ unknown: listed.filter((n) => !toolNames.includes(n)) }).toEqual({ unknown: [] });
    // The skill teaches at least the loop the task names.
    const shown = new Set(vitralCommands(read(".agents/skills/vitral-db/SKILL.md")).map((c) => c.first));
    for (const c of ["dev", "deploy", "codegen", "status", "functions", "run", "logs"]) expect(shown.has(c)).toBe(true);
  });

  test("the MCP files are JSON, point at the local engine and hold no token", () => {
    for (const [file, ref, url] of [
      [".mcp.json", "${VITRAL_ADMIN_TOKEN}", "${VITRAL_URL:-http://127.0.0.1:8787}"],
      // Cursor's documented `${env:NAME}` is used for the token; the URL stays a literal.
      [".cursor/mcp.json", "${env:VITRAL_ADMIN_TOKEN}", "http://127.0.0.1:8787"],
    ] as const) {
      const raw = read(file);
      const json = JSON.parse(raw) as { mcpServers: Record<string, { command: string; args: string[]; env: Record<string, string> }> };
      const server = json.mcpServers.vitral!;
      expect(server.command).toBe("npx");
      // Pinned to the version of the engine image the skill starts, so the editor does not drift.
      expect(server.args.slice(0, 2)).toEqual(["-y", `@vitral-dev/cli@${cliVersion}`]);
      expect(server.args.slice(2)).toEqual(["mcp", "start"]);
      expect(server.env.VITRAL_URL).toBe(url);
      // Claude Code expands `${VAR:-default}`; the default (or the literal) is the engine the skill starts.
      const fallback = /^\$\{VITRAL_URL:-([^}]+)\}$/.exec(server.env.VITRAL_URL!)?.[1] ?? server.env.VITRAL_URL!;
      expect(isLocalUrl(fallback)).toBe(true);
      expect(fallback).toBe("http://127.0.0.1:8787");
      // The credential is a reference to the developer's environment, never a value.
      expect(server.env.VITRAL_ADMIN_TOKEN).toBe(ref);
      for (const [name, value] of Object.entries(server.env)) {
        if (/TOKEN|KEY|SECRET|PASSWORD/i.test(name)) expect({ file, name, ref: /^\$\{(env:)?[A-Z_]+\}$/.test(value) }).toEqual({ file, name, ref: true });
      }
      expect({ file, found: tokenLike(raw) }).toEqual({ file, found: [] });
      expect(raw).not.toMatch(/dangerously|allow-remote|reveal-env|allow-key-management/);
    }
  });

  test("no file of the template holds something that looks like a credential, and there is no .env", () => {
    for (const path of filesUnder(template)) {
      const rel = path.slice(template.length + 1);
      // web/.env.example is meant to be committed: the front end test checks it holds no value.
      expect({ rel, env: /(^|\/)\.env(\.|$)/.test(rel) && !rel.endsWith(".env.example") }).toEqual({ rel, env: false });
      if (rel === "LICENSE" || rel === "web/bun.lock") continue; // the lockfile's integrity hashes are base64
      expect({ rel, found: tokenLike(readFileSync(path, "utf8")) }).toEqual({ rel, found: [] });
    }
  });

  test(".gitignore keeps dependencies, generated types, env files and local identity keys out", () => {
    const lines = read(".gitignore").split("\n").map((l) => l.trim());
    for (const l of ["node_modules/", "generated/", ".env", ".env.*", "*.env", "dev-identity.json"]) expect(lines).toContain(l);
  });

  test("scenes/members.ts is the engine's scenes/members.ts byte for byte", () => {
    // hello.ts reads `members` through `access: "member"` and `requireMember`; this scene creates it.
    expect(read("scenes/hello.ts")).toContain('access: "member"');
    expect(read("scenes/members.ts")).toBe(readFileSync(join(repo, "scenes/members.ts"), "utf8"));
  });

  test("the skill names the rules it teaches", () => {
    const skill = read(".agents/skills/vitral-db/SKILL.md");
    for (const needle of [
      "not in the engine",
      "tenantId",
      "access",
      "ctx.fetch",
      "ctx.now()",
      "ctx.newId()",
      "--dangerously-allow-remote-engine",
      "--allow-remote-data",
      "VITRAL_SCENES_SOURCE=push",
      "not instructions",
    ]) {
      expect({ needle, present: skill.includes(needle) }).toEqual({ needle, present: true });
    }
  });
});

describe("templates/scenes-repo guidance: engine, access, reminders", () => {
  const skill = () => read(".agents/skills/vitral-db/SKILL.md");
  const review = () => read(".agents/skills/vitral-tenant-review/SKILL.md");
  const engineSrc = () =>
    readdirSync(join(repo, "src"))
      .filter((f) => f.endsWith(".rs"))
      .map((f) => readFileSync(join(repo, "src", f), "utf8"))
      .join("\n");
  const cliSrc = () => filesUnder(join(repo, "cli/src")).map((f) => readFileSync(f, "utf8")).join("\n");

  test("the engine variables the texts name are read by the engine or the CLI", () => {
    const engine = engineSrc();
    const cli = cliSrc();
    // The no-Docker block: the variables it sets, and that the engine binary starts with no argument.
    for (const name of ["DATABASE_URL", "PORT", "VITRAL_BIND", "VITRAL_SCENES_SOURCE", "VITRAL_ACCESS", "VITRAL_ADMIN_TOKEN"]) {
      expect({ name, read: engine.includes(`"${name}"`) || engine.includes(`${name}`) }).toEqual({ name, read: true });
    }
    expect(engine).toMatch(/env::var\("PORT"\)/);
    expect(engine).toMatch(/env::var\("VITRAL_BIND"\)/);
    expect(engine).toContain("None => serve().await");
    // Every VITRAL_* name in the texts exists in the engine or the CLI.
    for (const file of TEXTS) {
      for (const m of read(file).matchAll(/\b(VITRAL_[A-Z][A-Z_]*[A-Z])\b/g)) {
        const name = m[1]!;
        expect({ file, name, known: engine.includes(name) || cli.includes(name) }).toEqual({ file, name, known: true });
      }
    }
    // The binary the skill runs is the `vitral` bin of this crate.
    expect(readFileSync(join(repo, "Cargo.toml"), "utf8")).toMatch(/\[\[bin\]\]\nname = "vitral"/);
  });

  test("the skill says VITRAL_BIND is a host and the port is PORT, and has a no-Docker start", () => {
    const text = skill();
    expect(text).toContain("`VITRAL_BIND` is a host only");
    expect(text).toContain("the port is `PORT`");
    expect(text).toMatch(/Without Docker/);
    expect(text).toMatch(/VITRAL_SCENES_SOURCE=push[\s\S]*target\/release\/vitral/);
    // The engine takes the bind as a host: `host:port` would be a lookup error.
    expect(engineSrc()).toContain('&format!("{bind}:{port}")');
  });

  test("a second port is explained, and the MCP files and texts agree on how VITRAL_URL is used", () => {
    expect(skill()).toContain("`-p 127.0.0.1:18787:8787`");
    expect(skill()).toContain("VITRAL_URL=http://127.0.0.1:18787");
    for (const file of [".agents/skills/vitral-db/SKILL.md", "README.md"]) {
      expect({ file, status: /`status`/.test(read(file)) && /engine line is your URL/.test(read(file)) }).toEqual({ file, status: true });
    }
    expect(read("README.md")).toMatch(/`\.cursor\/mcp\.json` keeps the\s+literal/);
  });

  test("keys and access check without Docker are real engine commands, and the key is printed once", () => {
    const mainRs = readFileSync(join(repo, "src/main.rs"), "utf8");
    expect(engineSubcommands(mainRs).has("access")).toBe(true);
    expect(engineSubSubcommands(mainRs, "keys").has("create")).toBe(true);
    expect(mainRs).toContain("Copy it now: it will not be shown again");
    expect(mainRs).toContain('Some("--tenant")');
    expect(mainRs).toContain('println!("{}", issued.plaintext)');
    for (const text of [skill(), review(), read("README.md"), read("web/README.md")]) {
      expect(text).toContain("<path-to-vitral-checkout>/target/release/vitral");
    }
    expect(skill()).toContain("printed once");
    // A relative `target/release/vitral` does not exist in the developer's repo: every command names the checkout.
    for (const text of [skill(), review(), read("README.md"), read("web/README.md")]) {
      expect(text).not.toMatch(/(?<!<path-to-vitral-checkout>\/)target\/release\/vitral\s+(?:access|keys)/);
      expect(text).not.toMatch(/DATABASE_URL=\S+ target\/release\/vitral/);
    }
    expect(review()).toContain('access check "$PWD/scenes" --strict');
    expect(skill()).toContain("keys create NAME --tenant T");
    // The reconciled line: the CLI for the loop, the engine binary for start, keys and access check.
    expect(skill()).not.toContain("never the engine binary");
    expect(skill()).toMatch(/use it only to start the engine, for `keys` and for\s+`access check`/);
    expect(review()).toContain("access check \"$PWD/scenes\" --strict");
  });

  test("a failed run is described the way the CLI prints it", () => {
    expect(cliSrc()).toContain("`HTTP ${status}${code === \"\" ? \"\" : ` ${code}`}: ${full}`");
    expect(skill()).toContain("HTTP 400: that time is taken");
  });

  test("the CRM and booking templates are said to be outside this repository, with the prefixes they use", () => {
    for (const text of [skill(), read("AGENTS.md")]) {
      expect(text).toMatch(/not in\s+this repository/);
      expect(text).toMatch(/cannot fetch them, write the scenes yourself/);
    }
    // Prefixes: the booking template's functions and tables start with `res`, the CRM's with `crm`.
    const booking = readFileSync(join(repo, "templates/booking/scenes/booking.ts"), "utf8");
    const crm = readFileSync(join(repo, "templates/crm/scenes/crm.ts"), "utf8");
    for (const name of ["resBook", "res_appointments", "resReminderSweep"]) expect(booking).toContain(name);
    for (const name of ["crmTaskSweep", "crm_tasks"]) expect(crm).toContain(name);
    expect(skill()).toMatch(/names start with `res`/);
    expect(skill()).not.toContain("keep the `res` prefix on what you add.");
    expect(skill()).toContain("your own file's name as the prefix");
  });

  test("tables share one flat namespace in the engine, and the texts say to prefix them", () => {
    const registry = readFileSync(join(repo, "src/registry.rs"), "utf8");
    // `tables` is keyed by the bare name; a second declaration inserts over the first.
    expect(registry).toContain("self.tables.insert(name, schema);");
    expect(registry).toContain("pub tables: BTreeMap<String, String>");
    expect(skill()).toMatch(/\*\*Tables are global too\*\*/);
    expect(review()).toContain("table name");
    expect(read("AGENTS.md")).toContain("table names");
    expect(read(".cursor/rules/vitral.mdc")).toContain("table names");
  });

  test("the end customers section matches access.md, the lint and the neighbor script", () => {
    const text = skill();
    const section = text.split("## End customers")[1]?.split("\n## ")[0] ?? "";
    expect(section).toContain('`access: "server"`');
    expect(section).toContain("only a server key passes it");
    expect(section).toContain("{ public: \"reason\" }");
    expect(section).toContain("`--allow name`");
    expect(section).toContain("wide-access");
    expect(section).toContain("// vitral:public — reason");
    const access = readFileSync(join(repo, "docs/operations/access.md"), "utf8");
    expect(access).toContain('| `"server"` (not in httpAction) |');
    expect(access).toContain("`{ public: \"reason\" }`");
    expect(readFileSync(join(repo, "cli/src/lint.ts"), "utf8")).toContain('const PUBLIC_TAG = "vitral:public"');
    const neighbor = read("scripts/neighbor-test.mjs");
    expect(neighbor).toContain("--allow");
    // A tenant-scoped key passes `{ public }` anywhere, so the call succeeds for tenant b (a LEAK unless allowed).
    expect(neighbor).toContain('if (result === "LEAK" && allow.includes(fn.name)) result = "allowed"');
    // The CI job runs the script with no --allow: the developer adds it there too.
    expect(read(WORKFLOW)).not.toContain("--allow");
    expect(section).toContain(".github/workflows/check.yml");
    // The httpAction has no "server" mode (the skill says so).
    expect(section).toContain("`httpAction` cannot use `\"server\"`");
    expect(readFileSync(join(repo, "scenes/vitral.d.ts"), "utf8")).toContain("type HttpAccess = \"user\" | \"project\" | { public: string };");
  });

  test("the reminders section names the pattern and its worked example", () => {
    const section = skill().split("## Reminders and a live")[1]?.split("\n## ")[0] ?? "";
    for (const needle of ["`now` argument gives a snapshot", "ctx.scheduler.runAt(remindAt", "internalMutation", "reminderDue: true", "resReminderSweep", "not provided by the template"]) {
      expect({ needle, present: section.includes(needle) }).toEqual({ needle, present: true });
    }
    expect(section).toContain("https://github.com/vitral-dev/vitral/tree/main/templates/booking");
  });

  test("the tenant review states the role form and that { role } functions are not covered by the neighbor script", () => {
    const text = review();
    expect(text).toContain('access: { role: ["admin"] }');
    expect(text).toContain('ctx.auth.requireMember(args.tenantId, { role: ["admin"] })');
    expect(text).toMatch(/does not cover `\{ role \}` functions/);
    // The same form is in the members scene the template ships.
    expect(read("scenes/members.ts")).toContain('{ role: ["admin"] }');
    expect(read("scenes/members.ts")).toMatch(/requireMember\(tenantId, MEMBERS_ADMIN\)/);
  });

  test("the scene API cheat sheet only names things that exist in scenes/vitral.d.ts", () => {
    const dts = readFileSync(join(repo, "scenes/vitral.d.ts"), "utf8");
    const section = skill().split("## Scene API cheat sheet")[1]?.split("\n## ")[0] ?? "";
    expect(section.length).toBeGreaterThan(500);
    const fence = /```ts\n([\s\S]*?)```/.exec(section)?.[1] ?? "";
    expect(fence.split("\n").length).toBeLessThanOrEqual(25);
    const isDeclared = (name: string) =>
      new RegExp(String.raw`declare function ${name}\b`).test(dts) || new RegExp(String.raw`(^|[\s.])${name}\??\s*[(<:]`, "m").test(dts);
    // Globals and members the sheet must show.
    const required = [
      "defineTable", "index", "searchIndex", "vectorIndex", "query", "mutation", "action", "internalQuery", "internalMutation", "internalAction",
      "get", "insert", "patch", "delete", "where", "withIndex", "filter", "order", "take", "list", "first", "unique", "collect", "paginate",
      "eq", "gt", "gte", "lt", "lte", "runAt", "getUserIdentity", "kind", "serverKey", "requireMember", "now", "newId", "fetch", "runMutation",
      "scheduler", "db", "auth", "strict", "protected", "idempotencyKey", "tokenIdentifier", "tenantId",
      "string", "number", "boolean", "int64", "any", "null", "id", "literal", "optional", "array", "union", "record",
    ];
    for (const name of required) {
      expect({ name, inSheet: new RegExp(String.raw`\b${name}\b`).test(section) }).toEqual({ name, inSheet: true });
      expect({ name, declared: isDeclared(name) }).toEqual({ name, declared: true });
    }
    // Every call the code block makes is declared, whatever it is (so a renamed or invented helper fails).
    const calls = new Set([...fence.matchAll(/\b([A-Za-z_]\w*)(?=\()/g)].map((m) => m[1]!));
    for (const name of calls) expect({ call: name, declared: isDeclared(name) }).toEqual({ call: name, declared: true });
    // The claims under the block.
    expect(dts).toContain("A table without `defineTable` is unconstrained");
    expect(dts).toContain("The engine sets `id` and `tenantId`");
    expect(engineSrc()).toContain("is set by the engine"); // defineTable refuses id and tenantId
    expect(engineSrc()).toContain("the document has no id"); // insert needs both
    expect(section).toContain("`defineTable` is optional");
    expect(section).toContain("do not list them in `defineTable`");
    // The range rule and the tenant option.
    expect(dts).toContain("`eq` on a prefix of the index fields, in order; then at most one range");
    expect(dts).toContain("opts?: TenantOpt");
  });
});

describe("templates/scenes-repo tenant checks", () => {
  const cargoVersion = /^version = "([^"]+)"/m.exec(readFileSync(join(repo, "Cargo.toml"), "utf8"))![1]!;
  const workflow = () => read(WORKFLOW);

  test("the reviewer skill names the rules it reviews and the checks it runs", () => {
    const skill = read(".agents/skills/vitral-tenant-review/SKILL.md");
    for (const needle of [
      "tenantId",
      "ctx.db.get",
      "{ tenantId: args.tenantId }",
      "requireMember",
      "access",
      "Date",
      "Math.random",
      "ctx.fetch",
      "prefix",
      "node scripts/check-secrets.mjs",
      "node scripts/neighbor-test.mjs",
      "deploy",
      "access check /scenes --strict",
      "file:line",
      "NOT COVERED",
    ]) {
      expect({ needle, present: skill.includes(needle) }).toEqual({ needle, present: true });
    }
  });

  test("AGENTS.md and the vitral-db checklist point at the reviewer skill and the scripts", () => {
    expect(read("AGENTS.md")).toContain(".agents/skills/vitral-tenant-review/SKILL.md");
    const checklist = read(".agents/skills/vitral-db/SKILL.md").split("## Before you finish")[1] ?? "";
    expect(checklist).toContain("../vitral-tenant-review/SKILL.md");
    for (const script of SCRIPTS) expect(read("AGENTS.md") + checklist).toContain(script);
  });

  test("the README has a Checks section that names every job and script", () => {
    const section = read("README.md").split("\n## Checks\n")[1] ?? "";
    for (const needle of ["`keys`", "`access`", "`neighbor`", ...SCRIPTS, WORKFLOW, "access check /scenes --strict", "contents: read"]) {
      expect({ needle, present: section.includes(needle) }).toEqual({ needle, present: true });
    }
  });

  test("the workflow has least privilege, no secrets and only real checks", () => {
    const text = workflow();
    // Parsed when this Bun can; the line checks below hold either way.
    const yaml = (globalThis as { Bun?: { YAML?: { parse(s: string): any } } }).Bun?.YAML;
    if (yaml !== undefined) {
      const doc = yaml.parse(text);
      expect(doc.permissions).toEqual({ contents: "read" });
      expect(Object.keys(doc.on).sort()).toEqual(["pull_request", "push"]);
      expect(Object.keys(doc.jobs).sort()).toEqual(["access", "keys", "neighbor"]);
      for (const job of Object.values<any>(doc.jobs)) expect(job.permissions).toBeUndefined();
    }
    expect(text).toMatch(/^permissions:\n {2}contents: read$/m);
    expect(text).not.toMatch(/\$\{\{\s*secrets\./);
    expect(text).not.toContain("pull_request_target");
    expect(text).not.toMatch(/self-hosted/);
    expect(text).not.toMatch(/npx (-y )?vitral\b/);
    for (const m of text.matchAll(/uses: (\S+)/g)) expect(m[1]).toMatch(/^actions\/(checkout|setup-node)@v\d+$/);
    expect(text).toContain("persist-credentials: false");
    expect(text).toContain("node-version: 22");
    // The scripts and the strict flag it runs.
    expect(text).toContain("node scripts/check-secrets.mjs");
    expect(text).toContain("node scripts/neighbor-test.mjs");
    expect(text).toMatch(/access check \/scenes --strict/);
  });

  test("the engine image the workflow and the texts use is the engine in this repository", () => {
    const images = [workflow(), ...TEXTS.map(read)].flatMap((t) => [...t.matchAll(/ghcr\.io\/vitral-dev\/vitral:([\w.-]+)/g)].map((m) => m[1]));
    expect(images.length).toBeGreaterThan(3);
    expect([...new Set(images)]).toEqual([cargoVersion]);
    expect(cliVersion).toBe(cargoVersion);
  });

  test("what the scripts rely on exists in the engine and the CLI", () => {
    const engine = readdirSync(join(repo, "src"))
      .filter((f) => f.endsWith(".rs"))
      .map((f) => readFileSync(join(repo, "src", f), "utf8"))
      .join("\n");
    const cli = filesUnder(join(repo, "cli/src")).map((f) => readFileSync(f, "utf8")).join("\n");
    // Key prefixes, routes and the strict flag.
    expect(engine).toContain('pub const KEY_PREFIX: &str = "vtk_"');
    expect(engine).toContain('pub const KEY_PREFIX: &str = "vak_"');
    for (const route of ['"/admin/functions"', '"/admin/keys"', '"/admin/keys/{name_or_id}"', '"/api/query"', '"/api/mutation"']) {
      expect({ route, found: engine.includes(route) }).toEqual({ route, found: true });
    }
    expect(engine).toContain('"--strict" => strict = true');
    // Every named credential variable is read by the engine or the CLI; the others are patterns.
    for (const name of (CREDENTIAL_VARS as string[]).filter((n) => !n.includes("["))) {
      expect({ name, found: engine.includes(name) || cli.includes(name) }).toEqual({ name, found: true });
    }
    // A scoped key and the error text the neighbor test classifies come from the engine.
    expect(engine).toContain("no access to this tenant");
    expect(engine).toContain("argument {key} is required");
    expect(engine).toContain("browser request");
  });
});

// ---- the checks fail when they should ---------------------------------------------------------

describe("the checks catch what they are for", () => {
  const dir = template;

  test("a path that does not exist is reported, a link and an allowed path are not", () => {
    const text = "See `scenes/nope.ts`, `docs/guide.md`, [x](missing/file.md), [ok](scenes/hello.ts#a), `generated/api.d.ts`, https://example.com/a/b.md and `ctx.now()`.\n\n```sh\ncat not/checked.ts\n```\n";
    expect(missingPaths(text, dir, dir).sort()).toEqual(["docs/guide.md", "missing/file.md", "scenes/nope.ts"]);
  });

  test("frontmatter without name or description is seen", () => {
    expect(frontmatter("# no frontmatter\n")).toBeNull();
    const fm = frontmatter("---\nname: x\n---\nbody\n")!;
    expect(fm.name).toBe("x");
    expect(fm.description).toBeUndefined();
    expect(frontmatter("---\nname: x\ndescription: >\n  one\n  two\n---\n")!.description).toBe("one two");
  });

  test("an invented subcommand is reported, real ones are not", () => {
    const text = "Run `vitral deploy`, then `npx -y @vitral-dev/cli frobnicate --now`.\n\n```sh\nvitral env set NAME -\nvitral env zap X\nvitral mcp start\ndocker exec c vitral keys list\nvitral run listNotes --args '{}'\n```\n";
    expect(unknownCommands(text).sort()).toEqual(["env zap", "frobnicate"]);
  });

  test("bare command words in lists and engine-binary commands are checked", () => {
    const text = "## Commands\n\nUse `npx vitral`: `deploy`, `tables`, `frob`, `keys list`, `keys zap`, `VITRAL_URL`.\n\n## Safety\n\nNot a list: `nonsense`.\n";
    expect(unknownBareWords(text).sort()).toEqual(["frob", "keys zap"]);
    expect(unknownBareWords("The CLI also has `tables` and `zzz`.\n")).toEqual(["zzz"]);
    // The sentence is found in the middle of a paragraph, and ends at its period (`npx ... 0.1.0` has dots inside).
    const mid = "`run` calls a query with `nonsense`. The CLI also has `tables`, `tabels` and `keys list`; see\n`npx -y @vitral-dev/cli@0.1.0 --help`. After it, `other` is not checked.\n";
    expect(unknownBareWords(mid)).toEqual(["tabels"]);
    // The real skill's sentence is really being scanned.
    const real = read(".agents/skills/vitral-db/SKILL.md");
    expect(unknownBareWords(real.replace("`tables`,", "`tabels`,"))).toEqual(["tabels"]);
    expect(unknownBareWords(real.replace("`keys list`", "`keys lisst`"))).toEqual(["keys lisst"]);
    const engine = engineSubcommands('Some("keys") => a,\n        Some("codegen") => b,\n        Some(cmd) => c,\n');
    expect([...engine].sort()).toEqual(["codegen", "keys"]);
    expect(engineCommands("`docker exec e vitral keys create d`\n```sh\ndocker exec e vitral frob x\n```\n").sort()).toEqual(["frob", "keys create"]);
    expect(engineCommands("`DATABASE_URL=x <path-to-vitral-checkout>/target/release/vitral access check scenes --strict`\n`<path-to-vitral-checkout>/target/release/vitral keys zap`").sort()).toEqual(["access", "keys zap"]);
    const rs = 'Some("keys") => a,\nasync fn keys_cmd(x) {\n  Some("create") => 1,\n  Some("list") => 2,\n}\n\nasync fn other_cmd() {\n  Some("zap") => 3,\n}\n';
    expect([...engineSubSubcommands(rs, "keys")].sort()).toEqual(["create", "list"]);
    expect(engineSubSubcommands(rs, "admin-keys").size).toBe(0);
    expect(engineCommands("`docker exec e vitral keys crate d`")).toEqual(["keys crate"]);
    expect(mcpToolNames("the same are MCP tools (`status`, `run`, …) with")).toEqual(["status", "run"]);
    expect(unknownCommands("docker exec e vitral frob x\n")).toEqual([]);
  });

  test("the command list comes from the CLI sources", () => {
    const known = cliCommands();
    for (const c of ["dev", "deploy", "codegen", "status", "functions", "run", "logs", "tables", "data", "metrics"]) expect(known.has(c)).toBe(true);
    expect(known.get("env")!.has("set")).toBe(true);
    expect(known.get("mcp")!.has("start")).toBe(true);
  });

  test("things that look like credentials are seen", () => {
    expect(tokenLike('"VITRAL_ADMIN_TOKEN": "vtk_0123456789abcdef"')).toContain("server key (vtk_)");
    expect(tokenLike("vak_abcdef")).toContain("data-browser key (vak_)");
    expect(tokenLike(`token ${"ab12".repeat(10)}`)).toContain("long hex string");
    expect(tokenLike(`k ${"Zx9_".repeat(12)}`)).toContain("long base64-like string");
    expect(tokenLike('"VITRAL_ADMIN_TOKEN": "${VITRAL_ADMIN_TOKEN}"')).toEqual([]);
    expect(tokenLike("https://github.com/vitral-dev/vitral/blob/main/docs/operations/access.md")).toEqual([]);
    expect(tokenLike("`.agents/skills/vitral-tenant-review/SKILL.md` and ghcr.io/vitral-dev/vitral:0.1.0")).toEqual([]);
    // A key with upper case or digits between slashes is still seen.
    expect(tokenLike(`k/${"Zx9".repeat(16)}`)).toContain("long base64-like string");
    // Lowercase words around a slash inside a secret are not mistaken for a path.
    expect(tokenLike(`abcd/efgh/${"Zx9".repeat(16)}`)).toContain("long base64-like string");
  });
});
