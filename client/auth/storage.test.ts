import { expect, test } from "bun:test";
import { decodeAccessToken, localExpiresAt } from "./jwt";
import { localStorageStorage, memoryStorage, parseRecord, serializeRecord, storageKey, type StoredRecord } from "./storage";
import { parseSyncMessage } from "./sync";
import { deploymentOrigin } from "./transport";
import { unsignedJwt } from "./test/fakes";

const access = unsignedJwt({ iss: "i", sub: "u1", sid: "s1", iat: 100, exp: 400 });
const good: StoredRecord = {
  v: 1,
  refreshToken: "rt_abc",
  accessToken: access,
  expiresAt: 1000,
  userId: "u1",
  sessionId: "s1",
  issuer: "i",
  updatedAt: 1,
};

test("v1 record: round trip", () => {
  expect(parseRecord(serializeRecord(good))).toEqual({ kind: "ok", record: good });
  expect(parseRecord(null)).toEqual({ kind: "none" });
  // Proxy mode: no refresh token in JS.
  expect(parseRecord(serializeRecord({ ...good, refreshToken: null })).kind).toBe("ok");
});

test("a malformed record is corrupt; v greater than 1 is future", () => {
  const bad = (patch: Record<string, unknown>) => JSON.stringify({ ...good, ...patch });
  for (const raw of [
    "no-json",
    "null",
    "[]",
    bad({ v: 0 }),
    bad({ v: "1" }),
    bad({ refreshToken: "" }),
    bad({ refreshToken: "has space" }),
    bad({ refreshToken: "x".repeat(513) }),
    bad({ accessToken: "two.parts" }),
    bad({ accessToken: null, refreshToken: null }),
    bad({ expiresAt: "1000" }),
    bad({ userId: "" }),
    bad({ sessionId: 5 }),
    bad({ issuer: null }),
    bad({ updatedAt: Number.NaN }),
  ]) {
    expect(parseRecord(raw).kind).toBe("corrupt");
  }
  expect(parseRecord(bad({ v: 2 })).kind).toBe("future");
  expect(parseRecord(JSON.stringify({ v: 3 })).kind).toBe("future");
});

test("key, origin, and local expiry", () => {
  expect(storageKey(deploymentOrigin("wss://x.vitral.dev/ws"))).toBe("vitral-auth:v1:https://x.vitral.dev");
  expect(deploymentOrigin("ws://127.0.0.1:3000")).toBe("http://127.0.0.1:3000");
  expect(() => deploymentOrigin("ftp://x")).toThrow();
  const claims = decodeAccessToken(access)!;
  expect(claims).toEqual({ iss: "i", sub: "u1", sid: "s1", iat: 100, exp: 400 });
  // From the local clock: 300 s lifetime minus 5 s, regardless of the server clock.
  expect(localExpiresAt(claims, 50_000)).toBe(50_000 + 295_000);
  expect(localExpiresAt({ exp: 400 }, 0)).toBe(395_000);
  expect(decodeAccessToken("a.!!!.c")).toBeNull();
});

test("memoryStorage is not shared", () => {
  const s = memoryStorage();
  expect(s.shared).toBe(false);
  s.set("k", "v");
  expect(s.get("k")).toBe("v");
  s.remove("k");
  expect(s.get("k")).toBeNull();
});

test("localStorageStorage: null if it cannot write; the event filters by key and area", () => {
  const throwing = {
    localStorage: {
      setItem() {
        throw new Error("quota");
      },
    } as unknown as Storage,
  };
  expect(localStorageStorage(throwing)).toBeNull();
  expect(localStorageStorage({})).toBeNull();

  const map = new Map<string, string>();
  const ls = {
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => void map.set(k, v),
    removeItem: (k: string) => void map.delete(k),
  } as unknown as Storage;
  const listeners = new Set<(e: StorageEvent) => void>();
  const win = {
    localStorage: ls,
    addEventListener: (_t: "storage", l: (e: StorageEvent) => void) => void listeners.add(l),
    removeEventListener: (_t: "storage", l: (e: StorageEvent) => void) => void listeners.delete(l),
  };
  const s = localStorageStorage(win)!;
  expect(s.shared).toBe(true);
  expect(map.size).toBe(0);
  let hits = 0;
  const stop = s.subscribe!("mine", () => {
    hits += 1;
  });
  const fire = (key: string | null, storageArea: unknown = ls) => {
    for (const l of listeners) l({ key, storageArea } as StorageEvent);
  };
  fire("mine");
  fire("other");
  fire(null);
  fire("mine", {});
  expect(hits).toBe(2);
  stop();
  fire("mine");
  expect(hits).toBe(2);
});

test("a channel message with another shape is dropped; extra fields do not pass", () => {
  expect(parseSyncMessage({ v: 1, kind: "signedOut", from: "t", sessionId: "s", refreshToken: "x" })).toEqual({
    v: 1,
    kind: "signedOut",
    from: "t",
    sessionId: "s",
  });
  expect(parseSyncMessage({ v: 2, kind: "changed", from: "t" })).toBeNull();
  expect(parseSyncMessage({ v: 1, kind: "other", from: "t" })).toBeNull();
  expect(parseSyncMessage("text")).toBeNull();
});
