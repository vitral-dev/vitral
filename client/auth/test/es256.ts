// Test P-256 keys and ES256 JWTs (WebCrypto). Not a test file.

export function b64urlBytes(bytes: Uint8Array): string {
  let text = "";
  for (const byte of bytes) text += String.fromCharCode(byte);
  return btoa(text).replace(/=+$/, "").replace(/\+/g, "-").replace(/\//g, "_");
}

function b64urlJson(value: unknown): string {
  return b64urlBytes(new TextEncoder().encode(JSON.stringify(value)));
}

export interface TestKey {
  kid: string;
  privateKey: CryptoKey;
  /** Public JWK as the engine publishes it (`use: sig`, `alg: ES256`). */
  publicJwk: Record<string, unknown>;
}

export async function es256Key(kid: string): Promise<TestKey> {
  const pair = (await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"])) as CryptoKeyPair;
  const jwk = (await crypto.subtle.exportKey("jwk", pair.publicKey)) as Record<string, unknown>;
  return {
    kid,
    privateKey: pair.privateKey,
    publicJwk: { kty: "EC", crv: "P-256", x: jwk.x, y: jwk.y, kid, alg: "ES256", use: "sig" },
  };
}

/** JWT signed with ES256 (64-byte r‖s). `header` adds or overrides header fields. */
export async function signJwt(
  key: TestKey,
  claims: Record<string, unknown>,
  o: { kid?: string; header?: Record<string, unknown> } = {},
): Promise<string> {
  const header = { alg: "ES256", typ: "JWT", kid: o.kid ?? key.kid, ...(o.header ?? {}) };
  const input = `${b64urlJson(header)}.${b64urlJson(claims)}`;
  const sig = new Uint8Array(
    await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, key.privateKey, new TextEncoder().encode(input)),
  );
  return `${input}.${b64urlBytes(sig)}`;
}

export function jwksOf(...keys: TestKey[]): { keys: Record<string, unknown>[] } {
  return { keys: keys.map((k) => k.publicJwk) };
}
