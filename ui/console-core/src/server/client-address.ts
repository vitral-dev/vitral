/**
 * Which address a request counts as, for the sign-in limiter.
 *
 * Same model as the engine's `VITRAL_TRUSTED_PROXIES` and
 * `VITRAL_TRUSTED_PROXY_HEADER`: a forwarded header is read only when the
 * TCP peer is in the trusted list, and then the client is the rightmost
 * address in that header (the hop the trusted proxy added). Anything to the
 * left of it is client-supplied and is never used. Without a trusted list,
 * or when the rightmost value is not an IP address, the peer is the key.
 *
 * Pure functions with no environment access: `config.ts` parses the
 * variables and `app.ts` applies the result.
 */

export interface IpAddress {
  family: 4 | 6;
  /** 4 bytes for IPv4, 16 for IPv6. IPv4-mapped IPv6 is stored as IPv4. */
  bytes: Uint8Array;
}

export interface IpNetwork {
  address: IpAddress;
  prefix: number;
}

export interface TrustedProxies {
  networks: readonly IpNetwork[];
  /** Lowercase header name, or `null` when no forwarded header is read. */
  header: string | null;
}

export const NO_TRUSTED_PROXIES: TrustedProxies = { networks: [], header: null };

/** Parse an IPv4 or IPv6 address, with or without `[ ]`. Zone ids and ports are not addresses. */
export function parseIp(text: string): IpAddress | null {
  let value = text.trim();
  if (value.startsWith("[") && value.endsWith("]")) value = value.slice(1, -1);
  if (value.includes(":")) return parseIpv6(value);
  const v4 = parseIpv4(value);
  return v4 ? { family: 4, bytes: v4 } : null;
}

function parseIpv4(text: string): Uint8Array | null {
  const parts = text.split(".");
  if (parts.length !== 4) return null;
  const bytes = new Uint8Array(4);
  for (let i = 0; i < 4; i += 1) {
    const part = parts[i] ?? "";
    // No leading zeros: `010` is ambiguous (octal in some parsers).
    if (!/^(0|[1-9][0-9]{0,2})$/.test(part)) return null;
    const value = Number(part);
    if (value > 255) return null;
    bytes[i] = value;
  }
  return bytes;
}

function parseIpv6(text: string): IpAddress | null {
  if (!/^[0-9a-fA-F:.]+$/.test(text)) return null;
  const halves = text.split("::");
  if (halves.length > 2) return null;
  const groups = (half: string): number[] | null => {
    if (half === "") return [];
    const out: number[] = [];
    const parts = half.split(":");
    for (let i = 0; i < parts.length; i += 1) {
      const part = parts[i] ?? "";
      if (i === parts.length - 1 && part.includes(".")) {
        const v4 = parseIpv4(part);
        if (!v4) return null;
        out.push(((v4[0] ?? 0) << 8) | (v4[1] ?? 0), ((v4[2] ?? 0) << 8) | (v4[3] ?? 0));
        continue;
      }
      if (!/^[0-9a-fA-F]{1,4}$/.test(part)) return null;
      out.push(parseInt(part, 16));
    }
    return out;
  };
  const head = groups(halves[0] ?? "");
  const tail = halves.length === 2 ? groups(halves[1] ?? "") : [];
  if (!head || !tail) return null;
  let all: number[];
  if (halves.length === 2) {
    const missing = 8 - head.length - tail.length;
    if (missing < 1) return null;
    all = [...head, ...new Array<number>(missing).fill(0), ...tail];
  } else {
    all = head;
  }
  if (all.length !== 8) return null;
  const bytes = new Uint8Array(16);
  all.forEach((group, i) => {
    bytes[i * 2] = group >> 8;
    bytes[i * 2 + 1] = group & 0xff;
  });
  // ::ffff:a.b.c.d is the IPv4 client of a dual-stack socket.
  const mapped = bytes.subarray(0, 10).every((byte) => byte === 0) && bytes[10] === 0xff && bytes[11] === 0xff;
  if (mapped) return { family: 4, bytes: bytes.slice(12) };
  return { family: 6, bytes };
}

/** `203.0.113.7`, `10.0.0.0/8`, `2001:db8::/32`. A bare address is a single-host network. */
export function parseNetwork(text: string): IpNetwork | null {
  const value = text.trim();
  const slash = value.indexOf("/");
  const address = parseIp(slash === -1 ? value : value.slice(0, slash));
  if (!address) return null;
  const max = address.family === 4 ? 32 : 128;
  if (slash === -1) return { address, prefix: max };
  const raw = value.slice(slash + 1);
  if (!/^[0-9]{1,3}$/.test(raw)) return null;
  let prefix = Number(raw);
  // An IPv4-mapped network (`::ffff:10.0.0.0/104`) becomes the IPv4 one.
  if (address.family === 4 && value.slice(0, slash).includes(":")) prefix -= 96;
  if (prefix < 0 || prefix > max) return null;
  return { address, prefix };
}

export function networkContains(network: IpNetwork, address: IpAddress): boolean {
  if (network.address.family !== address.family) return false;
  let bits = network.prefix;
  for (let i = 0; bits > 0; i += 1, bits -= 8) {
    const mask = bits >= 8 ? 0xff : (0xff << (8 - bits)) & 0xff;
    if (((network.address.bytes[i] ?? 0) & mask) !== ((address.bytes[i] ?? 0) & mask)) return false;
  }
  return true;
}

/** One stable text per address, so `::ffff:1.2.3.4` and `1.2.3.4` share a bucket. */
export function formatIp(address: IpAddress): string {
  if (address.family === 4) return Array.from(address.bytes).join(".");
  const groups: string[] = [];
  for (let i = 0; i < 16; i += 2) groups.push((((address.bytes[i] ?? 0) << 8) | (address.bytes[i + 1] ?? 0)).toString(16));
  return groups.join(":");
}

/** A header name the console may read: ASCII letters, digits, and `-`, at most 64. */
export function isHeaderName(name: string): boolean {
  return name.length > 0 && name.length <= 64 && /^[A-Za-z0-9-]+$/.test(name);
}

/**
 * The limiter key for a request. `peer` is the TCP peer address (from the
 * server, never from a header). Missing peer: `undefined`.
 *
 * `Headers.get` joins repeated lines with `, `, so the rightmost value is
 * the rightmost address across all lines of that header.
 */
export function clientAddress(peer: string | undefined, trust: TrustedProxies, headers: Headers): string | undefined {
  if (peer === undefined) return undefined;
  const peerIp = parseIp(peer);
  if (!peerIp) return peer;
  const peerKey = formatIp(peerIp);
  if (trust.header === null || !trust.networks.some((network) => networkContains(network, peerIp))) return peerKey;
  const value = headers.get(trust.header);
  if (value === null) return peerKey;
  const rightmost = value.split(",").pop() ?? "";
  const forwarded = parseIp(rightmost);
  return forwarded ? formatIp(forwarded) : peerKey;
}

/** `127.0.0.0/8`, `::1`, or `localhost`. Anything else (`0.0.0.0`, `::`, a public address) is not. */
export function isLoopbackHost(host: string): boolean {
  const value = host.trim().toLowerCase();
  if (value === "localhost") return true;
  const address = parseIp(value);
  if (!address) return false;
  if (address.family === 4) return address.bytes[0] === 127;
  return address.bytes.subarray(0, 15).every((byte) => byte === 0) && address.bytes[15] === 1;
}
