// The browser half of a passkey ceremony: the engine's JSON (binary fields in base64url) to and from
// what `navigator.credentials` takes. No requests and nothing kept.
import { fail, ok, type AuthResult } from "../core/client";

/** The part of `navigator.credentials` a ceremony uses. */
export type CredentialsLike = Pick<CredentialsContainer, "create" | "get">;

/** `navigator.credentials` when this page can use passkeys: WebAuthn, in a secure context. */
export function browserCredentials(): CredentialsLike | null {
  const scope = globalThis as { PublicKeyCredential?: unknown; navigator?: { credentials?: CredentialsLike }; isSecureContext?: boolean };
  if (typeof scope.PublicKeyCredential !== "function" || scope.isSecureContext === false) return null;
  return scope.navigator?.credentials ?? null;
}

export function toBase64Url(buffer: ArrayBuffer): string {
  let text = "";
  for (const byte of new Uint8Array(buffer)) text += String.fromCharCode(byte);
  return btoa(text).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/** Throws on anything that is not base64url. */
export function fromBase64Url(value: unknown): ArrayBuffer {
  if (typeof value !== "string" || !/^[A-Za-z0-9_-]*={0,2}$/.test(value)) throw new TypeError("not base64url");
  const text = atob(value.replace(/-/g, "+").replace(/_/g, "/").replace(/=+$/, ""));
  const bytes = new Uint8Array(text.length);
  for (let i = 0; i < text.length; i += 1) bytes[i] = text.charCodeAt(i);
  return bytes.buffer;
}

type Json = Record<string, unknown>;

function descriptors(value: unknown): PublicKeyCredentialDescriptor[] {
  if (!Array.isArray(value)) return [];
  return (value as Json[]).map((item) => ({ ...item, type: "public-key" as const, id: fromBase64Url(item.id) }));
}

export function creationOptions(json: Json): PublicKeyCredentialCreationOptions {
  const user = json.user as Json;
  return {
    ...json,
    challenge: fromBase64Url(json.challenge),
    user: { ...user, id: fromBase64Url(user.id) },
    excludeCredentials: descriptors(json.excludeCredentials),
  } as unknown as PublicKeyCredentialCreationOptions;
}

export function requestOptions(json: Json): PublicKeyCredentialRequestOptions {
  return {
    ...json,
    challenge: fromBase64Url(json.challenge),
    allowCredentials: descriptors(json.allowCredentials),
  } as unknown as PublicKeyCredentialRequestOptions;
}

/** `extensions` stays empty: the engine reads none of the outputs. */
function envelope(credential: PublicKeyCredential, response: Json): object {
  return { id: credential.id, rawId: toBase64Url(credential.rawId), type: credential.type, response, extensions: {} };
}

/** What a failed ceremony means. The browser's own text goes nowhere: it can name the site or the device. */
function ceremonyError(error: unknown): AuthResult<never> {
  const name = (error as { name?: unknown } | null)?.name;
  const detail = typeof name === "string" ? name : "ceremony";
  switch (name) {
    // The user closed the prompt, or it timed out. Browsers do not say which.
    case "NotAllowedError":
    case "AbortError":
      return fail("passkey_cancelled", { detail });
    // The authenticator already has one of `excludeCredentials`.
    case "InvalidStateError":
      return fail("passkey_exists", { detail });
    case "NotSupportedError":
      return fail("passkey_unsupported", { detail });
    // The page's domain is not the engine's `rpID`.
    case "SecurityError":
      return fail("misconfigured", { detail });
    default:
      return fail("passkey_failed", { detail });
  }
}

export async function createCredential(credentials: CredentialsLike, publicKey: Json): Promise<AuthResult<object>> {
  try {
    const created = (await credentials.create({ publicKey: creationOptions(publicKey) })) as PublicKeyCredential | null;
    if (!created) return fail("passkey_cancelled", { detail: "no credential" });
    const response = created.response as AuthenticatorAttestationResponse;
    const out: Json = {
      attestationObject: toBase64Url(response.attestationObject),
      clientDataJSON: toBase64Url(response.clientDataJSON),
    };
    const transports = response.getTransports?.();
    if (transports) out.transports = transports;
    return ok(envelope(created, out));
  } catch (error) {
    return ceremonyError(error);
  }
}

export async function getCredential(credentials: CredentialsLike, publicKey: Json): Promise<AuthResult<object>> {
  try {
    const got = (await credentials.get({ publicKey: requestOptions(publicKey) })) as PublicKeyCredential | null;
    if (!got) return fail("passkey_cancelled", { detail: "no credential" });
    const response = got.response as AuthenticatorAssertionResponse;
    const out: Json = {
      authenticatorData: toBase64Url(response.authenticatorData),
      clientDataJSON: toBase64Url(response.clientDataJSON),
      signature: toBase64Url(response.signature),
    };
    if (response.userHandle) out.userHandle = toBase64Url(response.userHandle);
    return ok(envelope(got, out));
  } catch (error) {
    return ceremonyError(error);
  }
}
