// scripts/dev-identity.ts: the token verifies with the public key it puts in auth.config.json, and
// nothing but a local issuer or origin is accepted.
import { expect, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  AUDIENCE,
  ISSUER,
  assertLocalIssuer,
  assertLocalOrigin,
  authConfig,
  generateKeyPair,
  signGuestToken,
} from "./dev-identity";

const decode = (part: string) => JSON.parse(Buffer.from(part, "base64url").toString("utf8"));

test("the guest token verifies with the jwksJson key and carries the expected claims", async () => {
  const { privateJwk } = await generateKeyPair();
  const identity = { issuer: ISSUER, audience: AUDIENCE, privateJwk };
  const config = authConfig(identity, ["http://localhost:5173"]);
  expect(Object.keys(config)).toEqual(["providers", "allowedOrigins"]);
  const provider = config.providers[0];
  expect(provider.issuer).toBe(ISSUER);
  expect(provider.applicationID).toBe(AUDIENCE);
  const pub = provider.jwksJson.keys[0];
  expect(pub).not.toHaveProperty("d");

  const now = 1_800_000_000_000;
  const { token, sub } = await signGuestToken(identity, { now, ttlSecs: 600, sub: "guest-test" });
  const [h, c, s] = token.split(".");
  expect(decode(h)).toEqual({ alg: "ES256", typ: "JWT", kid: pub.kid });
  const claims = decode(c);
  expect(claims).toMatchObject({ iss: ISSUER, aud: AUDIENCE, sub: "guest-test", iat: now / 1000, exp: now / 1000 + 600 });
  expect(sub).toBe("guest-test");

  const { kid: _kid, use: _use, alg: _alg, ...jwk } = pub;
  const key = await crypto.subtle.importKey("jwk", jwk, { name: "ECDSA", namedCurve: "P-256" }, false, ["verify"]);
  const ok = await crypto.subtle.verify(
    { name: "ECDSA", hash: "SHA-256" },
    key,
    Buffer.from(s, "base64url"),
    new TextEncoder().encode(`${h}.${c}`),
  );
  expect(ok).toBe(true);
});

test("only a local issuer, local origins and a short ttl", async () => {
  expect(() => assertLocalIssuer(ISSUER)).not.toThrow();
  for (const bad of ["https://localhost/x", "http://localhost", "http://localhost:8080/x", "http://example.com/x", "http://localhost.example.com/x"]) {
    expect(() => assertLocalIssuer(bad)).toThrow();
  }
  for (const ok of ["http://localhost:5173", "http://127.0.0.1:3000", "http://[::1]:5173"]) expect(() => assertLocalOrigin(ok)).not.toThrow();
  for (const bad of ["https://app.example.com", "http://localhost:5173/", "http://192.168.1.10:5173"]) {
    expect(() => assertLocalOrigin(bad)).toThrow();
  }
  const { privateJwk } = await generateKeyPair();
  await expect(signGuestToken({ issuer: "https://issuer.example.com/x", audience: AUDIENCE, privateJwk })).rejects.toThrow();
  await expect(signGuestToken({ issuer: ISSUER, audience: AUDIENCE, privateJwk }, { ttlSecs: 7 * 86_400 })).rejects.toThrow();
});

test("init writes the private key 0600 outside scenes/, and the config and template scene inside", async () => {
  const dir = mkdtempSync(join(tmpdir(), "vitral-dev-identity-"));
  try {
    const run = Bun.spawnSync(["bun", join(import.meta.dir, "dev-identity.ts"), "init", "--dir", dir], { stderr: "pipe" });
    expect(run.exitCode).toBe(0);
    expect(statSync(join(dir, "dev-identity.json")).mode & 0o777).toBe(0o600);
    const config = JSON.parse(readFileSync(join(dir, "scenes/auth.config.json"), "utf8"));
    expect(config.allowedOrigins).toEqual(["http://localhost:5173", "http://127.0.0.1:5173"]);
    expect(JSON.stringify(config)).not.toContain('"d"');
    expect(readFileSync(join(dir, "scenes/notes.ts"), "utf8")).toContain('access: "user"');
    expect(statSync(join(dir, "console.env")).mode & 0o777).toBe(0o600);
    const consoleEnv = readFileSync(join(dir, "console.env"), "utf8");
    expect(consoleEnv).toMatch(/^CONSOLE_SESSION_SECRET=[0-9a-f]{64}\n$/);
    expect(existsSync(join(dir, "scenes/console.env"))).toBe(false);
    // A second init keeps the secret, so open console sessions survive it.
    const again = Bun.spawnSync(["bun", join(import.meta.dir, "dev-identity.ts"), "init", "--dir", dir], { stderr: "pipe" });
    expect(again.exitCode).toBe(0);
    expect(readFileSync(join(dir, "console.env"), "utf8")).toBe(consoleEnv);

    const tok = Bun.spawnSync(["bun", join(import.meta.dir, "dev-identity.ts"), "token", "--dir", dir], { stderr: "pipe" });
    expect(tok.exitCode).toBe(0);
    expect(tok.stdout.toString().trim().split(".")).toHaveLength(3);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
