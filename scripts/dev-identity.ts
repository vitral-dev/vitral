// Development identity for a local engine (docker-compose.dev.yml), with no engine changes: an ES256
// key pair whose public half goes into auth.config.json as `jwksJson`, and short-lived guest tokens
// signed with the private half. The engine verifies them like any OIDC provider's JWT. Same pattern
// as a local OIDC provider.
//
// LOCAL ONLY. The issuer is always `http://localhost/…` and the files live in .vitral-dev/
// (gitignored). Never copy this auth.config.json or the key into a deployment that is not on your
// machine: anyone with dev-identity.json could sign in as anyone there.
//
//   bun scripts/dev-identity.ts init [--dir .vitral-dev] [--origin http://localhost:5173 ...] [--force]
//       Writes <dir>/dev-identity.json (private key, mode 0600), <dir>/scenes/auth.config.json
//       (public key, allowed origins) and copies templates/dev/scenes/*.ts into <dir>/scenes/
//       when missing. --force replaces the key pair (tokens signed before stop working after
//       the engine restarts). Also writes <dir>/console.env (mode 0600) with a random
//       CONSOLE_SESSION_SECRET for the dev compose console, when missing; --force keeps it.
//   bun scripts/dev-identity.ts token [--dir .vitral-dev] [--ttl 3600] [--sub guest-…] [--name …]
//       Prints one guest token on stdout (default 1 hour, at most 24 hours).
import { chmodSync, copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

type Jwk = JsonWebKey & { kid?: string };

interface Identity {
  issuer: string;
  audience: string;
  privateJwk: Jwk;
}

const repo = resolve(import.meta.dir, "..");
export const ISSUER = "http://localhost/vitral-dev-guest";
export const AUDIENCE = "vitral-dev";
const DEFAULT_ORIGINS = ["http://localhost:5173", "http://127.0.0.1:5173"];
const MAX_TTL = 86_400;

const b64url = (bytes: Uint8Array | ArrayBuffer) =>
  Buffer.from(bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes)).toString("base64url");
const b64json = (value: unknown) => b64url(new TextEncoder().encode(JSON.stringify(value)));

/** The issuer must be `http://localhost/…`: a token from here is never mistaken for a real provider's. */
export function assertLocalIssuer(issuer: string): void {
  let url: URL;
  try {
    url = new URL(issuer);
  } catch {
    throw new Error(`issuer is not a URL: ${issuer}`);
  }
  if (url.protocol !== "http:" || url.hostname !== "localhost" || url.port !== "" || url.pathname.length < 2) {
    throw new Error(`the dev issuer must be http://localhost/<path>, got ${issuer}`);
  }
  if (issuer.includes("|")) throw new Error("the issuer cannot contain |");
}

/** Origins the browser app may open the WebSocket from: local hosts only. */
export function assertLocalOrigin(origin: string): void {
  const url = new URL(origin);
  const local = ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  if (!local || url.origin !== origin) throw new Error(`not a local origin (scheme://host[:port]): ${origin}`);
}

export async function generateKeyPair(): Promise<{ privateJwk: Jwk; publicJwk: Jwk }> {
  const pair = (await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, [
    "sign",
    "verify",
  ])) as CryptoKeyPair;
  const kid = `dev-${Date.now().toString(36)}`;
  const priv = (await crypto.subtle.exportKey("jwk", pair.privateKey)) as Jwk;
  const pub = (await crypto.subtle.exportKey("jwk", pair.publicKey)) as Jwk;
  return {
    privateJwk: { kty: priv.kty, crv: priv.crv, x: priv.x, y: priv.y, d: priv.d, kid },
    publicJwk: { kty: pub.kty, crv: pub.crv, x: pub.x, y: pub.y, kid, use: "sig", alg: "ES256" },
  };
}

export function publicOf(privateJwk: Jwk): Jwk {
  const { kty, crv, x, y, kid } = privateJwk;
  return { kty, crv, x, y, kid, use: "sig", alg: "ES256" };
}

/** The engine's auth.config.json: one provider with the key inline, and the allowed origins. */
export function authConfig(identity: Identity, origins: string[]) {
  return {
    providers: [
      { issuer: identity.issuer, applicationID: identity.audience, jwksJson: { keys: [publicOf(identity.privateJwk)] } },
    ],
    allowedOrigins: origins,
  };
}

export async function signGuestToken(
  identity: Identity,
  opts: { ttlSecs?: number; sub?: string; name?: string; now?: number } = {},
): Promise<{ token: string; sub: string; expiresAt: number }> {
  assertLocalIssuer(identity.issuer);
  const ttl = opts.ttlSecs ?? 3600;
  if (!Number.isInteger(ttl) || ttl < 60 || ttl > MAX_TTL) throw new Error(`--ttl must be 60..${MAX_TTL} seconds`);
  const { kid, ...jwk } = identity.privateJwk;
  if (jwk.kty !== "EC" || jwk.crv !== "P-256" || !jwk.d || !kid) throw new Error("dev-identity.json: not an EC P-256 private key with kid");
  const key = await crypto.subtle.importKey("jwk", jwk, { name: "ECDSA", namedCurve: "P-256" }, false, ["sign"]);
  const iat = Math.floor((opts.now ?? Date.now()) / 1000);
  const sub = opts.sub ?? `guest-${crypto.randomUUID()}`;
  const claims = { iss: identity.issuer, aud: identity.audience, sub, name: opts.name ?? "Dev guest", iat, nbf: iat, exp: iat + ttl };
  const input = `${b64json({ alg: "ES256", typ: "JWT", kid })}.${b64json(claims)}`;
  // WebCrypto ECDSA gives r||s (IEEE P1363), which is the JWS ES256 signature format.
  const sig = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, key, new TextEncoder().encode(input));
  return { token: `${input}.${b64url(sig)}`, sub, expiresAt: (iat + ttl) * 1000 };
}

function parseArgs(argv: string[]) {
  const out: { dir: string; origins: string[]; force: boolean; ttl?: number; sub?: string; name?: string } = {
    dir: join(repo, ".vitral-dev"),
    origins: [],
    force: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const value = () => {
      const v = argv[++i];
      if (v === undefined) throw new Error(`${arg} needs a value`);
      return v;
    };
    if (arg === "--dir") out.dir = resolve(value());
    else if (arg === "--origin") out.origins.push(value());
    else if (arg === "--force") out.force = true;
    else if (arg === "--ttl") out.ttl = Number(value());
    else if (arg === "--sub") out.sub = value();
    else if (arg === "--name") out.name = value();
    else throw new Error(`unknown argument: ${arg}`);
  }
  return out;
}

/** `CONSOLE_SESSION_SECRET=<64 hex>`: the console's cookie key in docker-compose.dev.yml (env_file). */
export function consoleEnv(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(32));
  return `CONSOLE_SESSION_SECRET=${Buffer.from(bytes).toString("hex")}\n`;
}

function readIdentity(dir: string): Identity {
  const file = join(dir, "dev-identity.json");
  if (!existsSync(file)) throw new Error(`${file} does not exist: run \`bun scripts/dev-identity.ts init\` first`);
  return JSON.parse(readFileSync(file, "utf8")) as Identity;
}

async function init(o: ReturnType<typeof parseArgs>): Promise<void> {
  const origins = o.origins.length ? o.origins : DEFAULT_ORIGINS;
  for (const origin of origins) assertLocalOrigin(origin);
  const scenes = join(o.dir, "scenes");
  mkdirSync(scenes, { recursive: true });
  const keyFile = join(o.dir, "dev-identity.json");
  let identity: Identity;
  if (existsSync(keyFile) && !o.force) {
    identity = readIdentity(o.dir);
    console.error(`kept the key pair in ${keyFile} (--force replaces it)`);
  } else {
    const { privateJwk } = await generateKeyPair();
    identity = { issuer: ISSUER, audience: AUDIENCE, privateJwk };
    writeFileSync(keyFile, `${JSON.stringify(identity, null, 2)}\n`, { mode: 0o600 });
    chmodSync(keyFile, 0o600);
    console.error(`wrote ${keyFile} (private key, local only)`);
  }
  assertLocalIssuer(identity.issuer);
  const configFile = join(scenes, "auth.config.json");
  writeFileSync(configFile, `${JSON.stringify(authConfig(identity, origins), null, 2)}\n`);
  console.error(`wrote ${configFile} (issuer ${identity.issuer}, origins ${origins.join(" ")})`);
  const consoleFile = join(o.dir, "console.env");
  if (existsSync(consoleFile)) {
    console.error(`kept ${consoleFile} (console session secret)`);
  } else {
    writeFileSync(consoleFile, consoleEnv(), { mode: 0o600 });
    chmodSync(consoleFile, 0o600);
    console.error(`wrote ${consoleFile} (console session secret, local only)`);
  }
  const template = join(repo, "templates/dev/scenes");
  for (const name of readdirSync(template).filter((f) => f.endsWith(".ts"))) {
    const target = join(scenes, name);
    if (existsSync(target)) continue;
    copyFileSync(join(template, name), target);
    console.error(`copied templates/dev/scenes/${name}`);
  }
  console.error("restart the engine to load it: docker compose -f docker-compose.dev.yml restart vitral");
}

async function token(o: ReturnType<typeof parseArgs>): Promise<void> {
  const minted = await signGuestToken(readIdentity(o.dir), { ttlSecs: o.ttl, sub: o.sub, name: o.name });
  console.error(`sub ${minted.sub}, expires ${new Date(minted.expiresAt).toISOString()}`);
  console.log(minted.token);
}

if (import.meta.main) {
  const [command, ...rest] = process.argv.slice(2);
  try {
    const o = parseArgs(rest);
    if (command === "init") await init(o);
    else if (command === "token") await token(o);
    else throw new Error("usage: bun scripts/dev-identity.ts init|token [options] (see the header of this file)");
  } catch (err) {
    console.error(err instanceof Error ? err.message : String(err));
    process.exit(1);
  }
}
