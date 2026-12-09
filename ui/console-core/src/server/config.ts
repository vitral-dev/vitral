/**
 * Console host configuration from environment variables.
 *
 * | Variable | Default | Meaning |
 * |---|---|---|
 * | `VITRAL_URL` | `http://127.0.0.1:8787` | Engine base URL, reached from this server only |
 * | `CONSOLE_SESSION_SECRET` | required | 32+ characters; seals the session cookie |
 * | `CONSOLE_HOST` | `127.0.0.1` | Listen address |
 * | `CONSOLE_PORT` | `8790` | Listen port |
 * | `CONSOLE_SESSION_TTL_HOURS` | `8` | Session lifetime, 1–24 |
 * | `CONSOLE_COOKIE_SECURE` | `true` | `false` only for plain-HTTP development |
 * | `CONSOLE_DEV` | unset | `1` allows the insecure development secret and plain-HTTP cookies, on a loopback `CONSOLE_HOST` only |
 * | `CONSOLE_TRUSTED_PROXIES` | unset | Comma-separated IPs or CIDRs allowed to name the client |
 * | `CONSOLE_TRUSTED_PROXY_HEADER` | unset | One header name (e.g. `X-Forwarded-For`), read only from a trusted peer |
 * | `VITRAL_METRICS_TOKEN` | unset | The engine's metrics token (16+ characters). Optional: without it the Metrics screen says it is not configured |
 * | `VITRAL_CONSOLE_CLOUD_UPSELL` | `1` | `0` hides the "Vitral Cloud" links and section |
 */

import {
  isHeaderName,
  isLoopbackHost,
  NO_TRUSTED_PROXIES,
  parseNetwork,
  type IpNetwork,
  type TrustedProxies,
} from "./client-address";
import { MIN_METRICS_TOKEN_LENGTH, usableMetricsToken } from "./engine";
import { MIN_SESSION_SECRET_LENGTH } from "./session";

/**
 * Public on purpose: it only works on a loopback listen address (with
 * `CONSOLE_DEV=1`, which prints a warning). Anyone who knows it can forge a
 * session cookie, so the console refuses it on any other address.
 */
export const DEV_SESSION_SECRET = "vitral-console-insecure-development-secret-do-not-use";

export interface ConsoleConfig {
  engineUrl: string;
  sessionSecret: string;
  host: string;
  port: number;
  sessionTtlSeconds: number;
  secureCookies: boolean;
  dev: boolean;
  /** Who may name the client for the sign-in limiter. */
  trustedProxies: TrustedProxies;
  /**
   * `VITRAL_METRICS_TOKEN`, the same value the engine has, or `null` when it
   * is unset or unusable (the Metrics screen then says it is not configured).
   * Sent only to the engine's `GET /metrics`.
   */
  metricsToken: string | null;
  /**
   * Show the Vitral Cloud links (sidebar and a "Vitral Cloud" section).
   * On unless `VITRAL_CONSOLE_CLOUD_UPSELL` is `0` or `false`.
   */
  upsell: boolean;
  /** Printed at startup. Never contains a secret. */
  warnings: string[];
}

export class ConsoleConfigError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ConsoleConfigError";
  }
}

export function readConsoleConfig(env: Record<string, string | undefined>): ConsoleConfig {
  const warnings: string[] = [];
  const dev = env.CONSOLE_DEV === "1";

  let sessionSecret = env.CONSOLE_SESSION_SECRET ?? "";
  if (sessionSecret.length === 0) {
    if (!dev) {
      throw new ConsoleConfigError(
        "CONSOLE_SESSION_SECRET is required (32+ random characters, e.g. `openssl rand -hex 32`). Set CONSOLE_DEV=1 for local development only.",
      );
    }
    sessionSecret = DEV_SESSION_SECRET;
    warnings.push("CONSOLE_SESSION_SECRET is not set: using the public development secret. Do not expose this console.");
  } else if (sessionSecret.length < MIN_SESSION_SECRET_LENGTH) {
    throw new ConsoleConfigError(`CONSOLE_SESSION_SECRET must be at least ${MIN_SESSION_SECRET_LENGTH} characters.`);
  }

  const engineUrl = env.VITRAL_URL ?? "http://127.0.0.1:8787";
  if (env.VITRAL_URL === undefined) warnings.push(`VITRAL_URL is not set: using ${engineUrl}.`);

  const secureCookies = parseBool(env.CONSOLE_COOKIE_SECURE, "CONSOLE_COOKIE_SECURE") ?? !dev;
  if (!secureCookies) warnings.push("Session cookies are not marked Secure. Serve the console over HTTPS in production.");

  const ttlHours = parseIntIn(env.CONSOLE_SESSION_TTL_HOURS, "CONSOLE_SESSION_TTL_HOURS", 1, 24) ?? 8;
  const port = parseIntIn(env.CONSOLE_PORT, "CONSOLE_PORT", 1, 65535) ?? 8790;
  const host = env.CONSOLE_HOST ?? "127.0.0.1";

  if (sessionSecret === DEV_SESSION_SECRET) {
    if (!isLoopbackHost(host)) {
      throw new ConsoleConfigError(
        `The public development session secret only works on a loopback address, and CONSOLE_HOST is ${JSON.stringify(host)}. ` +
          "Set CONSOLE_SESSION_SECRET to 32+ random characters (e.g. `openssl rand -hex 32`) and do not set CONSOLE_DEV=1.",
      );
    }
    if (!dev) warnings.push("CONSOLE_SESSION_SECRET is the public development secret. Do not expose this console.");
  }

  const trustedProxies = readTrustedProxies(env, warnings);
  const metricsToken = readMetricsToken(env, warnings);
  const upsell = parseBool(env.VITRAL_CONSOLE_CLOUD_UPSELL, "VITRAL_CONSOLE_CLOUD_UPSELL") ?? true;

  return {
    engineUrl,
    sessionSecret,
    host,
    port,
    sessionTtlSeconds: ttlHours * 3600,
    secureCookies,
    dev,
    trustedProxies,
    metricsToken,
    upsell,
    warnings,
  };
}

/**
 * Metrics are optional: a missing or unusable token never stops startup.
 * A token that is set but unusable gets a warning (without its value).
 */
function readMetricsToken(env: Record<string, string | undefined>, warnings: string[]): string | null {
  const value = env.VITRAL_METRICS_TOKEN ?? "";
  if (value === "") return null;
  const token = usableMetricsToken(value);
  if (token === null) {
    warnings.push(
      `VITRAL_METRICS_TOKEN is set but unusable (it needs ${MIN_METRICS_TOKEN_LENGTH}+ visible characters, no spaces): the Metrics screen is off.`,
    );
  }
  return token;
}

/**
 * Both variables, or neither. An invalid value stops startup: a console
 * that silently ignored its proxy list would put every user behind the
 * proxy in one sign-in bucket.
 */
function readTrustedProxies(env: Record<string, string | undefined>, warnings: string[]): TrustedProxies {
  const list = (env.CONSOLE_TRUSTED_PROXIES ?? "").trim();
  const header = (env.CONSOLE_TRUSTED_PROXY_HEADER ?? "").trim();
  if (list === "" && header === "") return NO_TRUSTED_PROXIES;
  if (list === "") {
    throw new ConsoleConfigError("CONSOLE_TRUSTED_PROXY_HEADER is set but CONSOLE_TRUSTED_PROXIES is not. Set both, or neither.");
  }
  const networks: IpNetwork[] = [];
  for (const item of list.split(",")) {
    const network = parseNetwork(item);
    if (!network) {
      throw new ConsoleConfigError(`CONSOLE_TRUSTED_PROXIES has an entry that is not an IP address or CIDR: ${JSON.stringify(item.trim())}.`);
    }
    networks.push(network);
  }
  if (header === "") {
    warnings.push("CONSOLE_TRUSTED_PROXIES is set without CONSOLE_TRUSTED_PROXY_HEADER: the TCP peer is still the sign-in limiter key.");
    return { networks, header: null };
  }
  if (!isHeaderName(header)) {
    throw new ConsoleConfigError("CONSOLE_TRUSTED_PROXY_HEADER must be one header name (letters, digits, and -), such as X-Forwarded-For.");
  }
  return { networks, header: header.toLowerCase() };
}

function parseBool(value: string | undefined, name: string): boolean | undefined {
  if (value === undefined || value === "") return undefined;
  if (value === "true" || value === "1") return true;
  if (value === "false" || value === "0") return false;
  throw new ConsoleConfigError(`${name} must be true or false.`);
}

function parseIntIn(value: string | undefined, name: string, min: number, max: number): number | undefined {
  if (value === undefined || value === "") return undefined;
  const parsed = Number(value);
  if (!Number.isInteger(parsed) || parsed < min || parsed > max) {
    throw new ConsoleConfigError(`${name} must be an integer from ${min} to ${max}.`);
  }
  return parsed;
}
