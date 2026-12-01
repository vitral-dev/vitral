import { afterEach, describe, expect, test } from "bun:test";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { bundleScenes } from "../src/bundle.ts";
import { dev, main, type WatchFn } from "../src/cli.ts";
import type { Deps } from "../src/commands.ts";
import type { Config } from "../src/config.ts";
import { EngineClient, type HttpRequest, type HttpResponse } from "../src/http.ts";
import { Debouncer, DeployQueue } from "../src/queue.ts";
import { CLEAR, Reporter } from "../src/report.ts";
import { writeTypes } from "../src/types.ts";
import { appUnitJs, capture, engineBody, NOTES, project } from "./helpers.ts";

const TOKEN = "admin-token-for-cli-tests-0123456789";
const cleanups: (() => void)[] = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function until(check: () => boolean, ms = 5000): Promise<void> {
  const deadline = Date.now() + ms;
  while (!check()) {
    if (Date.now() > deadline) throw new Error("timed out");
    await sleep(5);
  }
}

/** A promise with its resolver. */
function gate<T = void>(): { promise: Promise<T>; open: (value: T) => void } {
  let open!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    open = r;
  });
  return { promise, open };
}

describe("DeployQueue", () => {
  test("saves during a deploy queue exactly one trailing deploy, and runs never overlap", async () => {
    let active = 0;
    let maxActive = 0;
    const gates: ReturnType<typeof gate>[] = [];
    let runs = 0;
    const queue = new DeployQueue(async () => {
      runs++;
      active++;
      maxActive = Math.max(maxActive, active);
      const g = gate();
      gates.push(g);
      await g.promise;
      active--;
    });
    queue.trigger();
    expect(queue.busy).toBe(true);
    for (let i = 0; i < 5; i++) queue.trigger();
    expect(queue.queued).toBe(true);
    expect(runs).toBe(1);
    gates[0]!.open();
    await until(() => runs === 2);
    expect(queue.queued).toBe(false);
    queue.trigger();
    gates[1]!.open();
    await until(() => runs === 3);
    gates[2]!.open();
    await queue.idle();
    expect(runs).toBe(3);
    expect(maxActive).toBe(1);
    expect(queue.busy).toBe(false);
  });

  test("a failing run does not stop the loop", async () => {
    let runs = 0;
    const queue = new DeployQueue(async () => {
      runs++;
      throw new Error("boom");
    });
    queue.trigger();
    queue.trigger();
    await queue.idle();
    expect(runs).toBe(2);
  });
});

test("Debouncer fires once after the quiet period", async () => {
  let fired = 0;
  const debounce = new Debouncer(30, () => fired++);
  debounce.poke();
  await sleep(10);
  debounce.poke();
  await sleep(10);
  debounce.poke();
  expect(fired).toBe(0);
  await until(() => fired === 1);
  await sleep(50);
  expect(fired).toBe(1);
  debounce.poke();
  debounce.cancel();
  await sleep(50);
  expect(fired).toBe(1);
});

describe("Reporter", () => {
  test("a new attempt clears the previous error block on a terminal", () => {
    const out = capture(true);
    const err = capture(true);
    const report = new Reporter(out, err);
    report.attempt("x");
    expect(err.text()).toBe("");
    report.failure("deploy failed: HTTP 400 invalid_bundle\nstack");
    report.attempt("x");
    expect(err.text().endsWith(CLEAR)).toBe(true);
    report.success("deployed abc");
    report.attempt("x");
    expect(err.text().split(CLEAR)).toHaveLength(2);
    // Lint warnings of a successful attempt are replaced too.
    report.warning("scenes/a.ts:1: action \"x\": use internalAction");
    report.success("deployed def");
    report.attempt("x");
    expect(err.text().split(CLEAR)).toHaveLength(3);
  });

  test("off a terminal it prints a separator instead", () => {
    const err = capture(false);
    const report = new Reporter(capture(), err);
    report.failure("bad");
    report.attempt("change detected");
    expect(err.text()).not.toContain(CLEAR);
    expect(err.text()).toMatch(/--- \d\d:\d\d:\d\d change detected ---/);
  });
});

/** A fake engine: records each deploy and lets the test decide when it answers. */
function fakeEngine() {
  const calls: { js: string; release: (res: HttpResponse) => void }[] = [];
  let inFlight = 0;
  let maxInFlight = 0;
  const transport = (req: HttpRequest) =>
    new Promise<HttpResponse>((resolvePromise) => {
      inFlight++;
      maxInFlight = Math.max(maxInFlight, inFlight);
      calls.push({
        js: appUnitJs(req.body),
        release: (res) => {
          inFlight--;
          resolvePromise(res);
        },
      });
    });
  return { calls, transport, maxInFlight: () => maxInFlight };
}

function ok(sha = "ab"): HttpResponse {
  return { status: 200, text: JSON.stringify(engineBody({ sha256: sha.repeat(32) })) };
}

function configFor(root: string): Config {
  return {
    command: "dev",
    url: "http://127.0.0.1:9",
    token: TOKEN,
    scenesDir: join(root, "scenes"),
    generatedDir: join(root, "generated"),
  };
}

describe("vitral dev", () => {
  test("saves during a deploy queue one trailing deploy of the latest tree, without overlap", async () => {
    const p = project({ "scenes/notes.ts": NOTES });
    cleanups.push(p.cleanup);
    const engine = fakeEngine();
    const deps: Deps = {
      client: new EngineClient("http://127.0.0.1:9", TOKEN, engine.transport),
      bundle: bundleScenes,
      writeTypes,
      cwd: p.root,
    };
    let emit: (file: string | null) => void = () => {};
    let closed = false;
    const watch: WatchFn = (_root, onChange) => {
      emit = onChange;
      return { close: () => (closed = true) };
    };
    const out = capture();
    const err = capture();
    const stop = gate();
    const running = dev(configFor(p.root), deps, new Reporter(out, err), { stop: stop.promise, watch, debounceMs: 20 });

    // The initial deploy.
    await until(() => engine.calls.length === 1);
    expect(engine.calls[0]!.js).toContain('"listNotes"');
    // Two saves while it is in flight: the second one wins, nothing is sent yet.
    writeFileSync(join(p.root, "scenes/notes.ts"), NOTES.replace("listNotes", "listNotesV2"));
    emit("notes.ts");
    await sleep(40);
    writeFileSync(join(p.root, "scenes/notes.ts"), NOTES.replace("listNotes", "listNotesV3"));
    emit("notes.ts");
    await sleep(60);
    expect(engine.calls).toHaveLength(1);
    engine.calls[0]!.release(ok("01"));
    // Exactly one trailing deploy, with the latest tree.
    await until(() => engine.calls.length === 2);
    expect(engine.calls[1]!.js).toContain('"listNotesV3"');
    engine.calls[1]!.release(ok("02"));
    await until(() => out.text().includes("deployed 020202020202"));
    await sleep(60);
    expect(engine.calls).toHaveLength(2);
    expect(engine.maxInFlight()).toBe(1);
    // Types were written after each successful deploy.
    expect(readFileSync(join(p.root, "generated/api.d.ts"), "utf8")).toContain("listNotes");

    stop.open();
    expect(await running).toBe(0);
    expect(closed).toBe(true);
    expect(out.text()).toContain("deployed 010101010101 (1 function)");
    expect(out.text()).toContain("vitral dev: stopped");
    expect(err.text()).toBe("");
  });

  test("a failed deploy prints the engine code and message and the next save retries", async () => {
    const p = project({ "scenes/notes.ts": NOTES });
    cleanups.push(p.cleanup);
    const engine = fakeEngine();
    const deps: Deps = {
      client: new EngineClient("http://127.0.0.1:9", TOKEN, engine.transport),
      bundle: bundleScenes,
      writeTypes,
      cwd: p.root,
    };
    let emit: (file: string | null) => void = () => {};
    const out = capture();
    const err = capture(true);
    const stop = gate();
    const running = dev(configFor(p.root), deps, new Reporter(out, err), {
      stop: stop.promise,
      watch: (_r, onChange) => {
        emit = onChange;
        return { close() {} };
      },
      debounceMs: 10,
    });
    await until(() => engine.calls.length === 1);
    engine.calls[0]!.release({
      status: 400,
      text: JSON.stringify({ error: "registro: ReferenceError: nope is not defined", code: "invalid_bundle" }),
    });
    await until(() => err.text().includes("invalid_bundle"));
    expect(err.text()).toContain("deploy failed: HTTP 400 invalid_bundle");
    expect(err.text()).toContain("ReferenceError: nope is not defined");
    expect(err.text()).not.toContain("defineTable"); // the bundle is not dumped

    // A syntax error is caught locally with file and line, and replaces the previous block.
    writeFileSync(join(p.root, "scenes/notes.ts"), `${NOTES}\nconst = ;\n`);
    emit("notes.ts");
    await until(() => err.text().includes("scenes/notes.ts:"));
    expect(err.text()).toContain(CLEAR);
    expect(engine.calls).toHaveLength(1);

    // The fix deploys.
    writeFileSync(join(p.root, "scenes/notes.ts"), NOTES);
    emit("notes.ts");
    await until(() => engine.calls.length === 2);
    engine.calls[1]!.release(ok());
    await until(() => out.text().includes("deployed"));
    stop.open();
    expect(await running).toBe(0);
  });

  test("a dead watcher ends dev with a non-zero code", async () => {
    const p = project({ "scenes/notes.ts": NOTES });
    cleanups.push(p.cleanup);
    const engine = fakeEngine();
    const err = capture();
    let fail: (e: Error) => void = () => {};
    const running = dev(
      configFor(p.root),
      { client: new EngineClient("http://x", TOKEN, engine.transport), bundle: bundleScenes, writeTypes, cwd: p.root },
      new Reporter(capture(), err),
      {
        stop: new Promise(() => {}),
        watch: (_r, _c, onError) => {
          fail = onError;
          return { close() {} };
        },
      },
    );
    await until(() => engine.calls.length === 1);
    fail(new Error("EMFILE"));
    expect(await running).toBe(1);
    expect(err.text()).toContain("EMFILE");
    engine.calls[0]!.release(ok());
  });

  test("a missing scenes directory fails before watching", async () => {
    const p = project({});
    cleanups.push(p.cleanup);
    const err = capture();
    const code = await dev(
      configFor(p.root),
      { client: new EngineClient("http://x", TOKEN, async () => ok()), bundle: bundleScenes, writeTypes, cwd: p.root },
      new Reporter(capture(), err),
      { stop: new Promise(() => {}), watch: () => ({ close() {} }) },
    );
    expect(code).toBe(1);
    expect(err.text()).toContain("scenes directory not found");
  });

  test("the real watcher sees a save in a subfolder (fs.watch, recursive)", async () => {
    const p = project({ "scenes/notes.ts": NOTES, "scenes/lib/util.ts": "export const x = 1;\n" });
    cleanups.push(p.cleanup);
    const engine = fakeEngine();
    const stop = gate();
    const out = capture();
    const running = dev(
      configFor(p.root),
      { client: new EngineClient("http://x", TOKEN, engine.transport), bundle: bundleScenes, writeTypes, cwd: p.root },
      new Reporter(out, capture()),
      { stop: stop.promise, debounceMs: 20 },
    );
    await until(() => engine.calls.length === 1);
    engine.calls[0]!.release(ok());
    await until(() => out.text().includes("deployed"));
    await sleep(100);
    writeFileSync(join(p.root, "scenes/lib/util.ts"), "export const x = 2;\n");
    await until(() => engine.calls.length === 2, 10000);
    engine.calls[1]!.release(ok());
    stop.open();
    expect(await running).toBe(0);
  });
});

describe("main", () => {
  test("deploy: bundle, lint warnings, deploy, types, one success line", async () => {
    const p = project({
      "scenes/notes.ts": NOTES,
      "scenes/legacy.ts": `action("legacyPing", { args: {}, handler: async () => null });\nfunction legacyHelper() { return 1; }\n`,
      "scenes/uses.ts": `internalQuery("u", { args: {}, handler: async () => legacyHelper() });\n`,
    });
    cleanups.push(p.cleanup);
    const engine = fakeEngine();
    const out = capture();
    const err = capture();
    const deps: Deps = {
      client: new EngineClient("http://x", TOKEN, engine.transport),
      bundle: bundleScenes,
      writeTypes,
      cwd: p.root,
    };
    const running = main(["deploy"], { stdout: out, stderr: err, env: { VITRAL_ADMIN_TOKEN: TOKEN }, cwd: p.root }, { deps });
    await until(() => engine.calls.length === 1);
    // The lint ran on the sources before the request and only warned.
    expect(err.text()).toContain('warning: scenes/legacy.ts:1: action "legacyPing"');
    expect(err.text()).toContain('warning: scenes/uses.ts:1: "legacyHelper" is declared at top level in scenes/legacy.ts');
    engine.calls[0]!.release(ok("cd"));
    expect(await running).toBe(0);
    expect(out.text()).toMatch(/deployed cdcdcdcdcdcd \(1 function\) in \d+ms, types in generated\//);
    expect(readFileSync(join(p.root, "generated/dataModel.d.ts"), "utf8")).toContain("DataModel");
    expect(err.text()).not.toContain(TOKEN);
    expect(out.text()).not.toContain(TOKEN);
  });

  test("codegen calls the dry-run route and writes the types", async () => {
    const p = project({ "scenes/notes.ts": NOTES });
    cleanups.push(p.cleanup);
    const urls: string[] = [];
    const bodies: string[] = [];
    const out = capture();
    const code = await main(
      ["codegen", "--generated", "src/_generated"],
      { stdout: out, stderr: capture(), env: { VITRAL_ADMIN_TOKEN: TOKEN }, cwd: p.root },
      {
        deps: {
          client: new EngineClient("http://x", TOKEN, async (req) => {
            urls.push(req.url);
            bodies.push(req.body);
            return { status: 200, text: JSON.stringify(engineBody({ appliedAt: null })) };
          }),
          bundle: bundleScenes,
          writeTypes,
          cwd: p.root,
        },
      },
    );
    expect(code).toBe(0);
    expect(urls).toEqual(["http://x/admin/codegen"]);
    expect(appUnitJs(bodies[0]!)).toContain("listNotes");
    expect(out.text()).toContain("types written to src/_generated/ (1 function, not deployed)");
    expect(readFileSync(join(p.root, "src/_generated/api.d.ts"), "utf8")).toContain("Api");
  });

  test("a failed deploy exits 1 and writes no types", async () => {
    const p = project({ "scenes/notes.ts": NOTES });
    cleanups.push(p.cleanup);
    const err = capture();
    const code = await main(
      ["deploy"],
      { stdout: capture(), stderr: err, env: { VITRAL_ADMIN_TOKEN: TOKEN }, cwd: p.root },
      {
        deps: {
          client: new EngineClient("http://x", TOKEN, async () => ({
            status: 409,
            text: JSON.stringify({ error: "deploy requires push mode: …", code: "push_mode_required" }),
          })),
          bundle: bundleScenes,
          writeTypes,
          cwd: p.root,
        },
      },
    );
    expect(code).toBe(1);
    expect(err.text()).toContain("deploy failed: HTTP 409 push_mode_required");
    expect(err.text()).toContain("VITRAL_SCENES_SOURCE=push");
    expect(() => readFileSync(join(p.root, "generated/api.d.ts"))).toThrow();
  });

  test("a bare import fails before any request", async () => {
    const p = project({ "scenes/a.ts": `import _ from "lodash";\nexport default _;\n` });
    cleanups.push(p.cleanup);
    let requests = 0;
    const err = capture();
    const code = await main(
      ["deploy"],
      { stdout: capture(), stderr: err, env: { VITRAL_ADMIN_TOKEN: TOKEN }, cwd: p.root },
      {
        deps: {
          client: new EngineClient("http://x", TOKEN, async () => {
            requests++;
            return ok();
          }),
          bundle: bundleScenes,
          writeTypes,
          cwd: p.root,
        },
      },
    );
    expect(code).toBe(1);
    expect(requests).toBe(0);
    expect(err.text()).toContain('scenes/a.ts:1:15: error: cannot import "lodash"');
  });

  test("usage errors exit 2, help and version exit 0", async () => {
    const io = () => ({ stdout: capture(), stderr: capture(), env: {}, cwd: "/tmp" });
    const missing = io();
    expect(await main(["deploy"], missing)).toBe(2);
    expect(missing.stderr.text()).toContain("missing admin token");
    const version = io();
    expect(await main(["-V"], version)).toBe(0);
    expect(version.stdout.text()).toBe("0.0.0\n");
    const help = io();
    expect(await main(["--help"], help)).toBe(0);
    expect(help.stdout.text()).toContain("Usage: vitral <command>");
  });
});
