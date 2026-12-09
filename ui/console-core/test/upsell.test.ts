import { describe, expect, test } from "bun:test";
import { readConsoleConfig, renderPage } from "../src/server";
import { CLOUD_UPSELL_META } from "../src/protocol";
import { ossModules } from "../src/oss";
import {
  CLOUD_FEATURE_IDS,
  CLOUD_FEATURES,
  CLOUD_GENERAL_LINK_IDS,
  CLOUD_LINKS,
  type CloudLinkId,
} from "../src/upsell/catalog";
import { cloudUrl, isCloudLinkId } from "../src/upsell/cloud-url";
import { mockEngine, pageRequest, signIn, testServer } from "./helpers";

const SECRET = "c".repeat(64);
const UTM = (campaign: string) => `utm_source=console&utm_medium=upgrade_link&utm_campaign=${campaign}`;

/** The only destinations the console may link to. */
const ALLOWED = new Set([
  "https://app.vitral.dev/signup",
  "https://vitral.dev/#plans",
  "https://vitral.dev/es/#plans",
  "https://docs.vitral.dev/whatsapp/",
  "https://docs.vitral.dev/channels/",
]);

describe("Vitral Cloud catalog", () => {
  test("lists the five hosted-only products, in order, with names", () => {
    expect([...CLOUD_FEATURE_IDS]).toEqual(["whatsapp-api", "channels", "knowledge", "si-gateway", "connected-flows"]);
    expect(CLOUD_FEATURES.map((feature) => [feature.id, feature.name])).toEqual([
      ["whatsapp-api", "WhatsApp API"],
      ["channels", "Channels"],
      ["knowledge", "Knowledge"],
      ["si-gateway", "SI Gateway"],
      ["connected-flows", "Connected Flows"],
    ]);
  });

  test("every destination is on the allowlist", () => {
    const urls = Object.values(CLOUD_LINKS).flatMap((entry) => [entry.url, ...Object.values(entry.urlByLanguage ?? {})]);
    expect(urls.length).toBeGreaterThan(0);
    for (const url of urls) expect(ALLOWED.has(url)).toBe(true);
    expect(Object.keys(CLOUD_LINKS).sort()).toEqual([...CLOUD_FEATURE_IDS, ...CLOUD_GENERAL_LINK_IDS].sort());
  });

  test("is frozen", () => {
    expect(Object.isFrozen(CLOUD_LINKS)).toBe(true);
    expect(Object.isFrozen(CLOUD_FEATURES)).toBe(true);
    for (const feature of CLOUD_FEATURES) expect(Object.isFrozen(feature)).toBe(true);
  });
});

describe("cloudUrl", () => {
  test("every product gets its destination and its own campaign", () => {
    expect(cloudUrl("whatsapp-api")).toBe(`https://docs.vitral.dev/whatsapp/?${UTM("whatsapp-api")}`);
    expect(cloudUrl("channels")).toBe(`https://docs.vitral.dev/channels/?${UTM("channels")}`);
    expect(cloudUrl("knowledge")).toBe(`https://app.vitral.dev/signup?${UTM("knowledge")}`);
    expect(cloudUrl("si-gateway")).toBe(`https://app.vitral.dev/signup?${UTM("si-gateway")}`);
    expect(cloudUrl("connected-flows")).toBe(`https://app.vitral.dev/signup?${UTM("connected-flows")}`);
    expect(cloudUrl("cloud")).toBe(`https://app.vitral.dev/signup?${UTM("cloud")}`);
  });

  test("the query goes before the #plans fragment", () => {
    expect(cloudUrl("plans")).toBe(`https://vitral.dev/?${UTM("plans")}#plans`);
    const parsed = new URL(cloudUrl("plans"));
    expect(parsed.hash).toBe("#plans");
    expect(parsed.searchParams.get("utm_campaign")).toBe("plans");
    expect(cloudUrl("plans").indexOf("?")).toBeLessThan(cloudUrl("plans").indexOf("#"));
  });

  test("a Spanish locale gets the Spanish plans page; others get English", () => {
    expect(cloudUrl("plans", { locale: "es" })).toBe(`https://vitral.dev/es/?${UTM("plans")}#plans`);
    expect(cloudUrl("plans", { locale: "es-MX" })).toBe(`https://vitral.dev/es/?${UTM("plans")}#plans`);
    expect(cloudUrl("plans", { locale: "ES_ar" })).toBe(`https://vitral.dev/es/?${UTM("plans")}#plans`);
    for (const locale of [undefined, "", "en", "en-US", "fr", "constructor", "__proto__", "toString"]) {
      expect(cloudUrl("plans", { locale })).toBe(`https://vitral.dev/?${UTM("plans")}#plans`);
    }
    // Pages without a Spanish version keep their one destination.
    expect(cloudUrl("channels", { locale: "es" })).toBe(`https://docs.vitral.dev/channels/?${UTM("channels")}`);
  });

  test("every URL is https, on the allowlist once the UTM is removed, and carries exactly the three UTM parameters", () => {
    for (const id of Object.keys(CLOUD_LINKS) as CloudLinkId[]) {
      for (const locale of ["en", "es"]) {
        const url = new URL(cloudUrl(id, { locale }));
        expect(url.protocol).toBe("https:");
        expect([...url.searchParams.keys()]).toEqual(["utm_source", "utm_medium", "utm_campaign"]);
        expect(url.searchParams.get("utm_source")).toBe("console");
        expect(url.searchParams.get("utm_medium")).toBe("upgrade_link");
        expect(url.searchParams.get("utm_campaign")).toBe(id);
        expect(ALLOWED.has(`${url.origin}${url.pathname}${url.hash}`)).toBe(true);
      }
    }
  });

  test("refuses anything not in the catalog", () => {
    for (const bad of ["", "pricing", "WhatsApp API", "https://example.com", "__proto__", "constructor", "toString", "hasOwnProperty"]) {
      expect(isCloudLinkId(bad)).toBe(false);
      expect(() => cloudUrl(bad as CloudLinkId)).toThrow("not a Vitral Cloud link");
    }
    expect(isCloudLinkId(undefined)).toBe(false);
    expect(() => cloudUrl(undefined as unknown as CloudLinkId)).toThrow();
  });
});

describe("VITRAL_CONSOLE_CLOUD_UPSELL", () => {
  const config = (value: string | undefined) => readConsoleConfig({ CONSOLE_SESSION_SECRET: SECRET, VITRAL_URL: "http://127.0.0.1:8787", VITRAL_CONSOLE_CLOUD_UPSELL: value });

  test("is on by default and when empty", () => {
    expect(config(undefined).upsell).toBe(true);
    expect(config("").upsell).toBe(true);
    expect(config("1").upsell).toBe(true);
    expect(config("true").upsell).toBe(true);
  });

  test("0 (or false) turns it off", () => {
    expect(config("0").upsell).toBe(false);
    expect(config("false").upsell).toBe(false);
  });

  test("another value stops startup", () => {
    expect(() => config("maybe")).toThrow("VITRAL_CONSOLE_CLOUD_UPSELL must be true or false.");
  });
});

describe("the page flag", () => {
  test("renderPage adds the meta tag only when asked", () => {
    expect(renderPage("dark")).not.toContain(CLOUD_UPSELL_META);
    expect(renderPage("dark", { upsell: false })).not.toContain(CLOUD_UPSELL_META);
    expect(renderPage("dark", { upsell: true })).toContain(`<meta name="${CLOUD_UPSELL_META}" content="on">`);
  });

  test("createConsoleServer is off by default and on with upsell: true", async () => {
    const off = testServer();
    const offHtml = await (await off.app.fetch(pageRequest("/login"))).text();
    expect(offHtml).not.toContain(CLOUD_UPSELL_META);

    const on = testServer(mockEngine(), { upsell: true });
    const onHtml = await (await on.app.fetch(pageRequest("/login"))).text();
    expect(onHtml).toContain(`<meta name="${CLOUD_UPSELL_META}" content="on">`);
    const cookie = await signIn(on.app);
    expect(await (await on.app.fetch(pageRequest("/data", cookie))).text()).toContain(CLOUD_UPSELL_META);
  });
});

describe("ossModules", () => {
  test("registers the Vitral Cloud section only when upsell is on", () => {
    expect(ossModules().some((module) => module.path === "/cloud")).toBe(false);
    expect(ossModules({ upsell: false }).some((module) => module.path === "/cloud")).toBe(false);
    const modules = ossModules({ upsell: true });
    expect(modules.at(-1)).toMatchObject({ id: "console:cloud", path: "/cloud", title: "Vitral Cloud" });
  });
});
