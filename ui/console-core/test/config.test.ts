import { describe, expect, test } from "bun:test";
import { ConsoleConfigError, DEV_SESSION_SECRET, readConsoleConfig } from "../src/server";

const SECRET = "b".repeat(64);

function configError(env: Record<string, string | undefined>): ConsoleConfigError {
  try {
    readConsoleConfig(env);
  } catch (error) {
    if (error instanceof ConsoleConfigError) return error;
    throw error;
  }
  throw new Error("expected a ConsoleConfigError");
}

describe("the public development secret", () => {
  test("works on a loopback listen address", () => {
    for (const host of [undefined, "127.0.0.1", "::1", "localhost"]) {
      const config = readConsoleConfig({ CONSOLE_DEV: "1", CONSOLE_HOST: host });
      expect(config.sessionSecret).toBe(DEV_SESSION_SECRET);
    }
  });

  test("is refused with CONSOLE_DEV=1 on a non-loopback address", () => {
    for (const host of ["0.0.0.0", "::", "203.0.113.7", "10.0.0.5", "console.example.com"]) {
      const error = configError({ CONSOLE_DEV: "1", CONSOLE_HOST: host });
      expect(error.message).toContain("loopback");
      expect(error.message).toContain("CONSOLE_SESSION_SECRET");
      expect(error.message).not.toContain(DEV_SESSION_SECRET);
    }
  });

  test("is refused when supplied as CONSOLE_SESSION_SECRET on a non-loopback address", () => {
    for (const dev of [undefined, "1"]) {
      const error = configError({ CONSOLE_DEV: dev, CONSOLE_SESSION_SECRET: DEV_SESSION_SECRET, CONSOLE_HOST: "0.0.0.0" });
      expect(error.message).toContain("loopback");
      expect(error.message).not.toContain(DEV_SESSION_SECRET);
    }
  });

  test("supplied on loopback without CONSOLE_DEV, it starts with a warning", () => {
    const config = readConsoleConfig({ CONSOLE_SESSION_SECRET: DEV_SESSION_SECRET });
    expect(config.warnings.join("\n")).toContain("public development secret");
    expect(config.warnings.join("\n")).not.toContain(DEV_SESSION_SECRET);
  });

  test("a real secret listens on any address, with or without CONSOLE_DEV", () => {
    expect(readConsoleConfig({ CONSOLE_SESSION_SECRET: SECRET, CONSOLE_HOST: "0.0.0.0" }).host).toBe("0.0.0.0");
    expect(readConsoleConfig({ CONSOLE_DEV: "1", CONSOLE_SESSION_SECRET: SECRET, CONSOLE_HOST: "::" }).host).toBe("::");
  });
});

describe("trusted proxies", () => {
  test("unset: no forwarded header is read", () => {
    const config = readConsoleConfig({ CONSOLE_SESSION_SECRET: SECRET });
    expect(config.trustedProxies).toEqual({ networks: [], header: null });
    expect(readConsoleConfig({ CONSOLE_SESSION_SECRET: SECRET, CONSOLE_TRUSTED_PROXIES: " ", CONSOLE_TRUSTED_PROXY_HEADER: "" }).trustedProxies.header).toBeNull();
  });

  test("a list and a header", () => {
    const config = readConsoleConfig({
      CONSOLE_SESSION_SECRET: SECRET,
      CONSOLE_TRUSTED_PROXIES: "172.16.0.0/12, 10.0.0.1,2001:db8::/32",
      CONSOLE_TRUSTED_PROXY_HEADER: "X-Forwarded-For",
    });
    expect(config.trustedProxies.header).toBe("x-forwarded-for");
    expect(config.trustedProxies.networks.map((network) => network.prefix)).toEqual([12, 32, 32]);
  });

  test("a list without a header keeps the peer and warns", () => {
    const config = readConsoleConfig({ CONSOLE_SESSION_SECRET: SECRET, CONSOLE_TRUSTED_PROXIES: "10.0.0.0/8" });
    expect(config.trustedProxies.header).toBeNull();
    expect(config.warnings.join("\n")).toContain("CONSOLE_TRUSTED_PROXY_HEADER");
  });

  test("invalid settings stop startup", () => {
    expect(configError({ CONSOLE_SESSION_SECRET: SECRET, CONSOLE_TRUSTED_PROXY_HEADER: "X-Forwarded-For" }).message).toContain(
      "CONSOLE_TRUSTED_PROXIES",
    );
    expect(configError({ CONSOLE_SESSION_SECRET: SECRET, CONSOLE_TRUSTED_PROXIES: "10.0.0.0/8,proxy.local" }).message).toContain(
      "proxy.local",
    );
    expect(configError({ CONSOLE_SESSION_SECRET: SECRET, CONSOLE_TRUSTED_PROXIES: "10.0.0.0/8,", CONSOLE_TRUSTED_PROXY_HEADER: "X-Forwarded-For" }).message).toContain(
      "CONSOLE_TRUSTED_PROXIES",
    );
    expect(
      configError({ CONSOLE_SESSION_SECRET: SECRET, CONSOLE_TRUSTED_PROXIES: "10.0.0.0/8", CONSOLE_TRUSTED_PROXY_HEADER: "X-Forwarded-For, X-Real-IP" }).message,
    ).toContain("one header name");
  });
});
