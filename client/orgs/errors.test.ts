import { expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import {
  ORGS_ENGINE_ERRORS,
  ORGS_ENGINE_PREFIXES,
  ORGS_ERROR_CODES,
  ORGS_SCENE_ERRORS,
  orgsErrorCode,
  toOrgsError,
} from "./errors";
import { VitralMutationError } from "../vitral";

const repo = resolve(import.meta.dir, "../..");
const scene = readFileSync(join(repo, "scenes/orgs/orgs.ts"), "utf8");

/** The texts of `throw new Error("…")` and of `return "…";` (messages built by a helper). */
function sceneMessages(): Set<string> {
  const out = new Set<string>();
  for (const m of scene.matchAll(/new Error\(("(?:[^"\\]|\\.)*")\)/g)) out.add(JSON.parse(m[1]));
  for (const m of scene.matchAll(/return ("(?:[^"\\]|\\.)*");/g)) out.add(JSON.parse(m[1]));
  return out;
}

test("every message the scene throws is mapped, and every mapped message is still in the scene", () => {
  const thrown = sceneMessages();
  expect(thrown.size).toBeGreaterThan(20);
  const unmapped = [...thrown].filter((m) => !(m in ORGS_SCENE_ERRORS));
  expect(unmapped).toEqual([]);
  const stale = Object.keys(ORGS_SCENE_ERRORS).filter((m) => !thrown.has(m));
  expect(stale).toEqual([]);
});

test("engine messages still exist in the engine source", () => {
  const src = readdirSync(join(repo, "src"))
    .filter((f) => f.endsWith(".rs"))
    .map((f) => readFileSync(join(repo, "src", f), "utf8"))
    .join("\n");
  for (const text of [...Object.keys(ORGS_ENGINE_ERRORS).filter((t) => t !== "disconnected"), ...Object.keys(ORGS_ENGINE_PREFIXES)]) {
    expect(src.includes(text)).toBe(true);
  }
  // `disconnected` comes from the client (`VitralMutationError`).
  expect(readFileSync(join(repo, "client/vitral.ts"), "utf8")).toContain('"disconnected"');
});

test("every code in the tables is a declared code, and every declared code is reachable or generic", () => {
  const used = new Set([...Object.values(ORGS_SCENE_ERRORS), ...Object.values(ORGS_ENGINE_ERRORS), ...Object.values(ORGS_ENGINE_PREFIXES)]);
  for (const code of used) expect(ORGS_ERROR_CODES).toContain(code);
  const unused = ORGS_ERROR_CODES.filter((c) => !used.has(c) && c !== "unknown");
  expect(unused).toEqual([]);
});

test("exact match, prefix match, unknown", () => {
  expect(orgsErrorCode("the organization needs at least one owner")).toBe("last_owner");
  expect(orgsErrorCode("no access to this tenant")).toBe("forbidden");
  expect(orgsErrorCode("no access")).toBe("forbidden");
  expect(orgsErrorCode("function not registered: orgs:sendInvitation")).toBe("misconfigured");
  expect(orgsErrorCode("something new")).toBe("unknown");
  // A text that merely contains another one does not count.
  expect(orgsErrorCode("invalid x invitation")).toBe("unknown");
});

test("toOrgsError keeps maybeApplied and turns transport failures into network", () => {
  const lost = toOrgsError(new VitralMutationError("disconnected", "disconnected", true));
  expect(lost).toEqual({ code: "network", message: "disconnected", maybeApplied: true });
  const full = toOrgsError(new VitralMutationError("queue full", "queue_full", false));
  expect(full.code).toBe("network");
  expect(full.maybeApplied).toBeUndefined();
  expect(toOrgsError(new Error("slug taken"))).toEqual({ code: "slug_taken", message: "slug taken" });
  expect(toOrgsError("invitation expired").code).toBe("invitation_expired");
});
