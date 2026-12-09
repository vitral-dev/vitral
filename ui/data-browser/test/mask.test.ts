import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";
import { parseRowsResponse } from "../src/core/contract";
import {
  AVOIDED_NAME_HITS,
  KNOWN_NAME_HITS,
  OPT_IN_NAME_PATTERNS,
  SECRET_MASK,
  SECRET_NAME_PATTERN,
  isEmailColumn,
  isSecretColumn,
  maskCell,
  maskJson,
  maskPage,
  maskRowResponse,
  partialEmail,
} from "../src/core/mask";

test("secret names follow the v1 substring regex, plus narrow exceptions", () => {
  const secret = [
    "password",
    "passwordHash",
    "passwordhash",
    "pass",
    "passwd",
    "passwords",
    "token",
    "accessToken",
    "accesstoken",
    "refresh_token",
    "tokens",
    "secret",
    "clientSecret",
    "clientsecret",
    "apiKey",
    "api_key",
    "API-KEY",
    "APIKey",
    "apikey",
    "api_keys",
    "apiKey2",
    "apitoken",
    "sessiontoken",
    "privateKey",
    "private_key",
    "privatekey",
    "private-key",
    "otp",
    "totp",
    "totpsecret",
    "hotp",
    "ssn",
    "ssnLast4",
    "cvv",
    "cvv2",
  ];
  for (const name of secret) {
    expect(isSecretColumn(name)).toBe(true);
  }

  const plain = ["name", "title", "amount", "note", "id", "compass", "passport", "tokenizer", "footnote", "cvc", "card", "phone", "curp", "rfc", "_doc"];
  for (const name of plain) expect(isSecretColumn(name)).toBe(false);
});

test("lowercase compounds the v1 regex matches are masked", () => {
  const compounds = ["passwordhash", "accesstoken", "clientsecret", "apitoken", "sessiontoken", "totpsecret"];
  for (const name of compounds) {
    expect(SECRET_NAME_PATTERN.test(name)).toBe(true);
    expect(isSecretColumn(name)).toBe(true);
    expect(JSON.stringify(maskCell(name, "hunter2-value"))).not.toContain("hunter2-value");
  }
});

test("substring false positives from the v1 regex stay visible", () => {
  for (const name of AVOIDED_NAME_HITS) {
    expect(SECRET_NAME_PATTERN.test(name)).toBe(true);
    expect(isSecretColumn(name)).toBe(false);
    expect(isEmailColumn(name)).toBe(false);
  }
  expect(isSecretColumn("tokenCount")).toBe(false);
  expect(isSecretColumn("tokensUsed")).toBe(false);
  expect(isSecretColumn("passwordLength")).toBe(false);
  expect(isSecretColumn("secretSize")).toBe(false);
  expect(isSecretColumn("apiKeyCount")).toBe(false);
  expect(isSecretColumn("passwordcompass")).toBe(true);
});

test("known name hits stay masked and are labeled as such", () => {
  expect(isSecretColumn("secretSauce")).toBe(true);
  expect(isSecretColumn("passRate")).toBe(true);
  expect(isSecretColumn("tokenId")).toBe(true);
  expect(isSecretColumn("otpEnabled")).toBe(true);
  expect(isEmailColumn("emailStatus")).toBe(true);
  expect(isSecretColumn("emailStatus")).toBe(false);
  expect(KNOWN_NAME_HITS).toContain("tokenId");
  expect(KNOWN_NAME_HITS).toContain("emailStatus");
});

test("emails match by name, including correo, and not by a metric suffix", () => {
  for (const name of ["email", "ownerEmail", "Email", "user_email", "e-mail", "correo", "correoElectronico", "email2"]) {
    expect(isEmailColumn(name)).toBe(true);
  }
  expect(isEmailColumn("emailCount")).toBe(false);
  expect(isEmailColumn("mail")).toBe(false);
  expect(isSecretColumn("email")).toBe(false);
});

test("correo columns are masked by name, even when the value is not an email", () => {
  for (const name of ["correo", "correoElectronico"]) {
    for (const value of ["sin correo", "n/a", ""]) {
      expect(maskCell(name, value)).toEqual({ t: "masked", kind: "email" });
    }
  }
  expect(maskCell("correo", "maria@acme.com")).toEqual({ t: "masked", kind: "email", preview: "m•••@a•••.com" });
  expect(isEmailColumn("correoCount")).toBe(false);
  expect(maskCell("correoCount", "n/a")).toBe("n/a");

  const masked = maskPage({
    columns: ["correo", "correoElectronico"],
    nextCursor: null,
    elapsedMs: 1,
    rows: [{ id: "c01", cells: ["sin correo", "n/a"] }],
  });
  expect(masked.rows[0]?.cells).toEqual([
    { t: "masked", kind: "email" },
    { t: "masked", kind: "email" },
  ]);
});

test("partial email keeps the first characters and the last label", () => {
  expect(partialEmail("jane@doe.com")).toBe("j•••@d•••.com");
  expect(partialEmail("john@domain.com")).toBe("j•••@d•••.com");
  expect(partialEmail("  Jane@Doe.com  ")).toBe("J•••@D•••.com");
  expect(partialEmail("a@b.co")).toBe("a•••@b•••.co");
  expect(partialEmail("user@mail.example.com")).toBe("u•••@m•••.com");
  expect(partialEmail("not an email")).toBeNull();
  expect(partialEmail("email me at jane@doe.com")).toBeNull();
  expect(partialEmail("a@b")).toBeNull();
  expect(partialEmail("")).toBeNull();
  const preview = partialEmail("jane@doe.com");
  expect(preview).not.toContain("jane");
  expect(preview).not.toContain("doe");
});

test("maskCell writes a masked cell and does not keep the raw value", () => {
  expect(SECRET_MASK).toBe("••••");
  expect(maskCell("password", "hunter2")).toEqual({ t: "masked", kind: "secret" });
  expect(maskCell("password", "jane@doe.com")).toEqual({ t: "masked", kind: "secret" });
  expect(JSON.stringify(maskCell("accessToken", "sekrit"))).not.toContain("sekrit");
  expect(maskCell("password", null)).toBeNull();
  expect(maskCell("password", { t: "num", v: "1" })).toEqual({ t: "masked", kind: "secret" });
  expect(maskCell("password", { t: "json", v: { n: 1 } })).toEqual({ t: "masked", kind: "secret" });
  expect(maskCell("password", { t: "trunc", preview: "abcd", bytes: 20, sqlType: "text" })).toEqual({
    t: "masked",
    kind: "secret",
  });

  expect(maskCell("email", "jane@doe.com")).toEqual({ t: "masked", kind: "email", preview: "j•••@d•••.com" });
  expect(maskCell("email", "maria@acme.com")).toEqual({ t: "masked", kind: "email", preview: "m•••@a•••.com" });
  expect(maskCell("email", "not-an-email")).toEqual({ t: "masked", kind: "email" });
  expect(maskCell("email", "")).toEqual({ t: "masked", kind: "email" });
  expect(maskCell("contact", "jane@doe.com")).toEqual({ t: "masked", kind: "email", preview: "j•••@d•••.com" });
  expect(maskCell("note", "email me at jane@doe.com")).toBe("email me at jane@doe.com");
  expect(maskCell("title", "hello")).toBe("hello");
  expect(maskCell("tokenCount", "12")).toBe("12");
  expect(maskCell("amount", { t: "num", v: "10" })).toEqual({ t: "num", v: "10" });
});

test("masking is idempotent and strips a raw preview", () => {
  const email = maskCell("email", "jane@doe.com");
  expect(maskCell("email", email)).toEqual(email);
  expect(maskCell("password", { t: "masked", kind: "secret", preview: "hunter2" })).toEqual({ t: "masked", kind: "secret" });
  expect(maskCell("email", { t: "masked", kind: "email", preview: "jane@doe.com" })).toEqual({ t: "masked", kind: "email" });
  expect(maskCell("email", { t: "masked", kind: "email", preview: "j•••@doe.com" })).toEqual({ t: "masked", kind: "email" });
  expect(maskCell("email", { t: "masked", kind: "email", preview: "j•••@d•••.com" })).toEqual({
    t: "masked",
    kind: "email",
    preview: "j•••@d•••.com",
  });
});

test("phone, curp, rfc, and card stay visible unless the caller opts in", () => {
  expect(maskCell("phone", "555-0100")).toBe("555-0100");
  expect(maskCell("curp", "ABCD")).toBe("ABCD");
  expect(maskCell("userRfc", "XAXX")).toBe("XAXX");
  expect(maskCell("cardNumber", "4242")).toBe("4242");
  expect(maskCell("cvc", "123")).toBe("123");
  expect(maskCell("phoneCount", "2", { extraNamePatterns: OPT_IN_NAME_PATTERNS })).toBe("2");
  expect(maskCell("hotel", "tel", { extraNamePatterns: OPT_IN_NAME_PATTERNS })).toBe("tel");
  for (const name of ["phone", "telephone", "mobile", "curp", "userRfc", "cardNumber", "cvc"]) {
    expect(maskCell(name, "value", { extraNamePatterns: OPT_IN_NAME_PATTERNS })).toEqual({ t: "masked", kind: "secret" });
  }
  const source = readFileSync(join(import.meta.dir, "../src/core/mask.ts"), "utf8");
  expect(source).toContain("Off by default");
  expect(source).toContain("UX hygiene");
  expect(source).toContain("not a security boundary against the admin token");
});

test("maskPage rewrites a page and leaves a fixture page unchanged", () => {
  const raw = JSON.parse(readFileSync(join(import.meta.dir, "../contract/fixtures/rows-response.json"), "utf8"));
  const page = parseRowsResponse(raw);
  expect(page).not.toBeNull();
  if (!page) return;
  expect(maskPage(page)).toEqual(page);

  const masked = maskPage({
    columns: ["title", "email", "password"],
    nextCursor: null,
    elapsedMs: 3,
    rows: [
      { id: "s01", cells: ["hello", "jane@doe.com", "hunter2"] },
      { id: "s02", cells: ["keep", null, { t: "num", v: "1" }] },
    ],
  });
  expect(masked.rows[0]?.cells[0]).toBe("hello");
  expect(masked.rows[0]?.cells[1]).toEqual({ t: "masked", kind: "email", preview: "j•••@d•••.com" });
  expect(masked.rows[0]?.cells[2]).toEqual({ t: "masked", kind: "secret" });
  expect(masked.rows[1]?.cells[1]).toBeNull();
  expect(JSON.stringify(masked)).not.toContain("hunter2");
  expect(JSON.stringify(masked)).not.toContain("jane@doe.com");
});

test("system columns are not masked just because the value is an email", () => {
  expect(maskCell("id", "user@acme.com")).toBe("user@acme.com");
  expect(maskCell("tenantId", "tenant@acme.com")).toBe("tenant@acme.com");
  expect(maskCell("table", "logs@acme.com")).toBe("logs@acme.com");
  expect(maskCell("ownerId", "user@acme.com")).toEqual({ t: "masked", kind: "email", preview: "u•••@a•••.com" });
  expect(maskCell("id", { t: "trunc", preview: "user@acme.com", bytes: 20, sqlType: "text" })).toEqual({
    t: "trunc",
    preview: "user@acme.com",
    bytes: 20,
    sqlType: "text",
  });
});

test("legacy_logs _doc and nested apiKey are masked", () => {
  const tables = JSON.parse(readFileSync(join(import.meta.dir, "../contract/fixtures/tables-response.json"), "utf8")) as {
    tables: { name: string; declared: boolean; columns: { name: string; hiddenByDefault: boolean; sqlType: string }[] }[];
  };
  const legacy = tables.tables.find((item) => item.name === "legacy_logs");
  expect(legacy?.declared).toBe(false);
  expect(legacy?.columns.map((column) => column.name)).toEqual(["id", "tenantId", "_doc"]);
  const doc = legacy?.columns.find((column) => column.name === "_doc");
  expect(doc?.hiddenByDefault).toBe(false);
  expect(doc?.sqlType).toBe("jsonb");

  const password = "hunter2";
  const apiKey = "sekrit-api-key-value";
  const email = "jane@doe.com";
  const masked = maskPage({
    columns: ["id", "tenantId", "table", "_doc", "meta"],
    nextCursor: null,
    elapsedMs: 1,
    rows: [
      {
        id: "row-1",
        cells: [
          "user@acme.com",
          "tenant@acme.com",
          "logs@acme.com",
          {
            t: "json",
            v: { password, note: "ok", owner: { apiKey, email }, id: "user@acme.com" },
          },
          { t: "json", v: { profile: { apiKey: "nested-api-key" }, title: "ada" } },
        ],
      },
    ],
  });
  expect(masked.rows[0]?.cells[0]).toBe("user@acme.com");
  expect(masked.rows[0]?.cells[1]).toBe("tenant@acme.com");
  expect(masked.rows[0]?.cells[2]).toBe("logs@acme.com");
  expect(masked.rows[0]?.cells[3]).toEqual({
    t: "json",
    v: { password: "••••", note: "ok", owner: { apiKey: "••••", email: "j•••@d•••.com" }, id: "user@acme.com" },
  });
  expect(masked.rows[0]?.cells[4]).toEqual({
    t: "json",
    v: { profile: { apiKey: "••••" }, title: "ada" },
  });
  const text = JSON.stringify(masked);
  expect(text).not.toContain(password);
  expect(text).not.toContain(apiKey);
  expect(text).not.toContain("nested-api-key");
  expect(text).not.toContain(email);
});

test("maskJson masks keys and email-shaped strings at any depth", () => {
  const secret = "hunter2";
  const apiKey = "sekrit-api-key-value";
  const masked = maskJson({
    title: "ada",
    passwordhash: secret,
    items: [{ clientsecret: "client-secret-value" }, "jane@doe.com", "hello"],
    meta: { sessiontoken: apiKey, tokenCount: 4 },
    id: "user@acme.com",
    password: { hash: secret, nested: { apiKey } },
  });
  expect(masked).toEqual({
    title: "ada",
    passwordhash: "••••",
    items: [{ clientsecret: "••••" }, "j•••@d•••.com", "hello"],
    meta: { sessiontoken: "••••", tokenCount: 4 },
    id: "user@acme.com",
    password: "••••",
  });
  const text = JSON.stringify(masked);
  expect(text).not.toContain(secret);
  expect(text).not.toContain(apiKey);
  expect(text).not.toContain("client-secret-value");
  expect(text).not.toContain("jane@doe.com");
  expect(maskJson(masked)).toEqual(masked);
});

test("trunc previews mask by name, by parsed keys, and fail closed when cut off", () => {
  expect(maskCell("password", { t: "trunc", preview: "hunter2", bytes: 20, sqlType: "text" })).toEqual({
    t: "masked",
    kind: "secret",
  });
  const parsed = maskCell("meta", {
    t: "trunc",
    preview: '{"apiKey":"sekrit-api-key-value","title":"ada"}',
    bytes: 40,
    sqlType: "jsonb",
  });
  expect(parsed).toEqual({
    t: "trunc",
    preview: '{"apiKey":"••••","title":"ada"}',
    bytes: 40,
    sqlType: "jsonb",
  });
  expect(JSON.stringify(parsed)).not.toContain("sekrit-api-key-value");

  const cut = maskCell("_doc", {
    t: "trunc",
    preview: '{"password":"hunter2","note":"hi',
    bytes: 20000,
    sqlType: "jsonb",
  });
  expect(cut).toEqual({ t: "trunc", preview: "••••", bytes: 20000, sqlType: "jsonb" });
  expect(JSON.stringify(cut)).not.toContain("hunter2");

  const prose = maskCell("note", {
    t: "trunc",
    preview: "see jane@doe.com soon",
    bytes: 30,
    sqlType: "text",
  });
  expect(prose).toEqual({ t: "trunc", preview: "••••", bytes: 30, sqlType: "text" });
  expect(JSON.stringify(prose)).not.toContain("jane@doe.com");

  expect(maskCell("blob", { t: "trunc", preview: "abcd", bytes: 10, sqlType: "text" })).toEqual({
    t: "trunc",
    preview: "abcd",
    bytes: 10,
    sqlType: "text",
  });
});

test("maskRowResponse masks values and leaves the envelope tenant", () => {
  const apiKey = "sekrit-api-key-value";
  const masked = maskRowResponse({
    id: "row-1",
    tenantId: "tenant@acme.com",
    bytes: 40,
    values: {
      title: "ada",
      apiKey,
      nested: { password: "hunter2", email: "jane@doe.com" },
      id: "user@acme.com",
      tenantId: "other@acme.com",
      table: "logs@acme.com",
    },
  });
  expect(masked.tenantId).toBe("tenant@acme.com");
  expect(masked.id).toBe("row-1");
  expect(masked.values).toEqual({
    title: "ada",
    apiKey: "••••",
    nested: { password: "••••", email: "j•••@d•••.com" },
    id: "user@acme.com",
    tenantId: "other@acme.com",
    table: "logs@acme.com",
  });
  const text = JSON.stringify(masked);
  expect(text).not.toContain(apiKey);
  expect(text).not.toContain("hunter2");
  expect(text).not.toContain("jane@doe.com");
});

test("partialEmail matches the engine's mask_email fixture", () => {
  const fixture = JSON.parse(readFileSync(join(import.meta.dir, "../contract/fixtures/mask-email.json"), "utf8")) as {
    cases: { input: string; preview: string | null }[];
  };
  expect(fixture.cases.length).toBeGreaterThanOrEqual(8);
  for (const item of fixture.cases) {
    expect(partialEmail(item.input)).toBe(item.preview);
  }
});
