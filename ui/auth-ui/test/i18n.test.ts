import { expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import en from "../messages/en.json";
import es from "../messages/es.json";
import { AUTH_ERROR_CODES } from "../src/core/errors";
import { createTranslator, errorMessage, interpolate, mergeMessages, type Messages } from "../src/core/i18n";

function flatten(messages: Messages, prefix = ""): Map<string, string> {
  const out = new Map<string, string>();
  for (const [key, value] of Object.entries(messages)) {
    const path = prefix ? `${prefix}.${key}` : key;
    if (typeof value === "string") out.set(path, value);
    else for (const [k, v] of flatten(value, path)) out.set(k, v);
  }
  return out;
}

const flatEn = flatten(en as Messages);
const flatEs = flatten(es as Messages);

function placeholders(text: string): string[] {
  return [...text.matchAll(/\{([A-Za-z0-9_]+)\}/g)].map((m) => m[1]).sort();
}

test("en and es have the same keys", () => {
  expect([...flatEs.keys()].sort()).toEqual([...flatEn.keys()].sort());
});

test("every error code has a message in both catalogs, plus rate_limited_retry", () => {
  for (const code of [...AUTH_ERROR_CODES, "rate_limited_retry"]) {
    expect(flatEn.has(`errors.${code}`)).toBe(true);
    expect(flatEs.has(`errors.${code}`)).toBe(true);
  }
  // No error message for a code that does not exist.
  const extra = [...flatEn.keys()]
    .filter((k) => k.startsWith("errors."))
    .map((k) => k.slice(7))
    .filter((c) => c !== "rate_limited_retry" && !(AUTH_ERROR_CODES as readonly string[]).includes(c));
  expect(extra).toEqual([]);
});

test("every key the screens ask for is in both catalogs", () => {
  const used = new Set<string>();
  for (const dir of ["react", "orgs"]) {
    const root = join(import.meta.dir, "../src", dir);
    for (const file of readdirSync(root)) {
      const text = readFileSync(join(root, file), "utf8");
      // `t("a.b"` and both sides of `t(on ? "a.b" : "a.c"`.
      for (const call of text.matchAll(/\bt\(([^()]*)/g)) for (const key of call[1].matchAll(/"([a-zA-Z]+(?:\.[a-zA-Z]+)+)"/g)) used.add(key[1]);
    }
  }
  expect(used.size).toBeGreaterThan(100);
  for (const key of used) expect({ key, en: flatEn.has(key), es: flatEs.has(key) }).toEqual({ key, en: true, es: true });
});

test("placeholders match per key, and no string is empty", () => {
  for (const [key, text] of flatEn) {
    expect(placeholders(flatEs.get(key)!)).toEqual(placeholders(text));
    expect(text.trim()).not.toBe("");
    expect(flatEs.get(key)!.trim()).not.toBe("");
  }
});

test("fallback chain: exact locale, then language, then bundled language, then en, then the key", () => {
  const messages = {
    "es-MX": { signIn: { title: "Entrar (MX)" } },
    es: { signIn: { submit: "Entrar" } },
    en: { signIn: { title: "Log in" } },
  };
  const mx = createTranslator({ locale: "es-MX", messages });
  expect(mx("signIn.title")).toBe("Entrar (MX)");
  expect(mx("signIn.submit")).toBe("Entrar");
  expect(mx("signUp.title")).toBe("Crear una cuenta");
  expect(mx("does.not.exist")).toBe("does.not.exist");
  expect(mx.language).toBe("es");

  const fr = createTranslator({ locale: "fr-FR" });
  expect(fr("signUp.title")).toBe("Create an account");
  expect(fr.language).toBe("en");

  // An override object that only exists for a missing key falls through to bundled en.
  const partial = createTranslator({ locale: "es", messages: { es: { errors: {} } } });
  expect(partial("errors.unknown")).toBe("Algo salió mal. Inténtalo de nuevo.");
  expect(createTranslator()("signIn.title")).toBe("Sign in");
});

test("mergeMessages replaces one string and keeps its siblings", () => {
  const merged = mergeMessages(en as Messages, { signIn: { title: "Welcome back" } });
  const t = createTranslator({ locale: "en", messages: { en: merged } });
  expect(t("signIn.title")).toBe("Welcome back");
  expect(t("signIn.submit")).toBe("Sign in");
  expect((en as { signIn: { title: string } }).signIn.title).toBe("Sign in");
});

test("interpolation: known variables replaced, unknown left as is, no ICU", () => {
  expect(interpolate("At least {min} characters.", { min: 10 })).toBe("At least 10 characters.");
  expect(interpolate("{a} and {b}", { a: 1 })).toBe("1 and {b}");
  expect(interpolate("{__proto__}", {})).toBe("{__proto__}");
});

test("errorMessage: retry seconds, unknown code falls back, detail is never shown", () => {
  const t = createTranslator({ locale: "es" });
  expect(errorMessage({ code: "rate_limited", retryAfterSeconds: 30 }, t)).toBe("Demasiados intentos. Vuelve a intentarlo en 30 segundos.");
  expect(errorMessage({ code: "rate_limited" }, t)).toBe("Demasiados intentos. Espera unos minutos y vuelve a intentarlo.");
  expect(errorMessage({ code: "invalid_credentials", detail: "secret detail" }, t)).toBe("Ese correo o esa contraseña no es válido.");
  expect(errorMessage({ code: "nope" as "unknown" }, t)).toBe("Algo salió mal. Inténtalo de nuevo.");
});
