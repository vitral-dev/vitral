// Against the real engine: `scenes/orgs/orgs.ts` with an email hook that sends nothing, our own
// JWT provider (`jwksJson`), and `createOrgsClient` on top of `VitralClient`. The invitation secret
// is read from `jobs` with psql, as the email would carry it; it is never printed.
import { afterAll, beforeAll, expect, test } from "bun:test";
import { copyFileSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { VitralClient } from "../vitral";
import { es256Key, jwksOf, signJwt, type TestKey } from "../auth/test/es256";
import { psql, startServer, type TestServer } from "../auth/test/server";
import { createOrgsClient, type Org, type OrgsClient } from "./index";

const ISSUER = "https://issuer.orgs.test";
const AUDIENCE = "vitral-orgs";
const HOOK = `
internalAction("orgs:sendInvitation", {
  args: {
    tenantId: v.string(), invitationId: v.string(), token: v.string(), email: v.string(),
    orgName: v.string(), inviterName: v.string(), role: v.string(), expiresAt: v.number(), resend: v.boolean(),
  },
  handler: async () => null,
});
`;

let server: TestServer | null = null;
let key: TestKey;
let dir = "";
const stops: (() => void)[] = [];

beforeAll(async () => {
  key = await es256Key("orgs-k1");
  dir = mkdtempSync(join(tmpdir(), "vitral-orgs-it-"));
  copyFileSync(resolve(import.meta.dir, "../../scenes/orgs/orgs.ts"), join(dir, "orgs.ts"));
  writeFileSync(join(dir, "orgs_hook.ts"), HOOK);
  writeFileSync(
    join(dir, "auth.config.json"),
    JSON.stringify({ providers: [{ issuer: ISSUER, applicationID: AUDIENCE, jwksJson: jwksOf(key) }] }),
  );
  server = await startServer({ dbPrefix: "vitral_orgs_", env: { SCENES_DIR: dir } });
}, 150_000);

afterAll(async () => {
  for (const stop of stops.splice(0)) stop();
  await server?.stop();
  if (dir) rmSync(dir, { recursive: true, force: true });
}, 30_000);

async function user(sub: string, email = `${sub}@example.test`): Promise<{ orgs: OrgsClient; client: VitralClient }> {
  const now = Math.floor(Date.now() / 1000);
  const token = await signJwt(key, {
    iss: ISSUER,
    aud: AUDIENCE,
    sub,
    name: sub,
    email,
    email_verified: true,
    iat: now,
    exp: now + 3600,
  });
  const client = new VitralClient(server!.wsUrl);
  client.setAuth(() => token);
  return { orgs: createOrgsClient(client), client };
}

async function until(check: () => boolean, ms = 10_000): Promise<void> {
  const start = Date.now();
  while (!check()) {
    if (Date.now() - start > ms) throw new Error("timed out");
    await Bun.sleep(10);
  }
}

async function tokenOf(invitationId: string): Promise<string> {
  const sql =
    "SELECT args->>'token' FROM jobs WHERE name = 'orgs:sendInvitation' " +
    `AND args->>'invitationId' = '${invitationId.replaceAll("'", "''")}' ORDER BY idempotency_key DESC LIMIT 1`;
  const out = (await psql(server!.dbUrl, ["-tAc", sql])).trim();
  if (!/^[0-9A-Z]{32}$/.test(out)) throw new Error("no invitation in jobs");
  return out;
}

test("create, invite, accept, change role and leave, with live lists and coded errors", async () => {
  const ana = await user("ana");
  const beto = await user("beto");

  const created = await ana.orgs.create({ name: "Acme", slug: "acme" });
  if (!created.ok) throw new Error(created.error.message);
  const orgId = created.value.orgId;
  const taken = await beto.orgs.create({ name: "Other", slug: "acme" });
  expect(taken).toEqual({ ok: false, error: { code: "slug_taken", message: "slug taken" } });

  let mine: Org[] | null = null;
  stops.push(beto.orgs.watchMine((v) => (mine = v)));
  await until(() => mine !== null);
  expect(mine!).toEqual([]);

  const invited = await ana.orgs.invite(orgId, "beto@example.test", "member");
  if (!invited.ok) throw new Error(invited.error.message);
  const ref = { orgId, invitationId: invited.value.invitationId, token: await tokenOf(invited.value.invitationId) };

  const wrong = await beto.orgs.acceptInvitation({ ...ref, token: "0".repeat(32) });
  expect(wrong.ok ? null : wrong.error.code).toBe("invitation_invalid");

  let preview: unknown = null;
  const stopPreview = beto.orgs.watchPreview(ref, (v) => (preview = v));
  await until(() => preview !== null);
  expect(preview).toMatchObject({ orgName: "Acme", role: "member", status: "pending", emailMatches: true });
  stopPreview();

  const accepted = await beto.orgs.acceptInvitation(ref);
  expect(accepted).toEqual({ ok: true, value: { orgId, role: "member" } });
  await until(() => (mine ?? []).length === 1);
  expect(mine![0]).toEqual({ orgId, name: "Acme", slug: "acme", role: "member" });

  // A member cannot invite; the error arrives with its code.
  const denied = await beto.orgs.invite(orgId, "x@example.test", "member");
  expect(denied.ok ? null : denied.error.code).toBe("forbidden");

  const promoted = await ana.orgs.setRole(orgId, `${ISSUER}|beto`, "admin");
  expect(promoted.ok).toBe(true);
  await until(() => mine?.[0]?.role === "admin");

  const last = await ana.orgs.leave(orgId);
  expect(last.ok ? null : last.error.code).toBe("last_owner");

  // Once removed, `orgs:get` answers `forbidden` on the same subscription.
  const errors: string[] = [];
  let role: string | null = null;
  stops.push(beto.orgs.watchOrg(orgId, (v) => (role = v.role), (e) => errors.push(e.code)));
  await until(() => role === "admin");
  const removed = await ana.orgs.removeMember(orgId, `${ISSUER}|beto`);
  expect(removed).toEqual({ ok: true, value: { removed: true } });
  await until(() => errors.includes("forbidden"));
  await until(() => (mine ?? [1]).length === 0);
}, 60_000);
