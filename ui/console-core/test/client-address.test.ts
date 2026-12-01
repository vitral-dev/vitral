import { describe, expect, test } from "bun:test";
import { clientAddress, isLoopbackHost, NO_TRUSTED_PROXIES, parseIp, parseNetwork, type TrustedProxies } from "../src/server";
import { formatIp, networkContains } from "../src/server/client-address";

function trust(list: string[], header: string | null = "x-forwarded-for"): TrustedProxies {
  return { networks: list.map((item) => parseNetwork(item) ?? fail(item)), header };
}

function fail(item: string): never {
  throw new Error(`not a network: ${item}`);
}

function ip(text: string): string {
  const parsed = parseIp(text);
  return parsed ? formatIp(parsed) : "invalid";
}

describe("address parsing", () => {
  test("IPv4 and IPv6, with IPv4-mapped addresses folded into IPv4", () => {
    expect(ip("203.0.113.7")).toBe("203.0.113.7");
    expect(ip("::ffff:203.0.113.7")).toBe("203.0.113.7");
    expect(ip("[2001:db8::1]")).toBe("2001:db8:0:0:0:0:0:1");
    expect(ip("2001:DB8:0:0:0:0:0:1")).toBe("2001:db8:0:0:0:0:0:1");
    expect(ip("::1")).toBe("0:0:0:0:0:0:0:1");
    expect(ip("::")).toBe("0:0:0:0:0:0:0:0");
  });

  test("anything else is not an address", () => {
    for (const text of ["", "unknown", "1.2.3", "1.2.3.4.5", "256.1.1.1", "01.2.3.4", "1.2.3.4:80", "fe80::1%eth0", "1::2::3", "1:2:3:4:5:6:7:8:9", "example.com"]) {
      expect(parseIp(text)).toBeNull();
    }
  });

  test("networks and containment", () => {
    const net = parseNetwork("10.0.0.0/8");
    expect(net).not.toBeNull();
    if (!net) return;
    expect(networkContains(net, parseIp("10.200.3.4") ?? fail("x"))).toBe(true);
    expect(networkContains(net, parseIp("11.0.0.1") ?? fail("x"))).toBe(false);
    expect(networkContains(net, parseIp("::ffff:10.1.1.1") ?? fail("x"))).toBe(true);
    const host = parseNetwork("172.18.0.1");
    expect(host?.prefix).toBe(32);
    const v6 = parseNetwork("2001:db8::/32");
    expect(v6 && networkContains(v6, parseIp("2001:db8:ffff::1") ?? fail("x"))).toBe(true);
    expect(v6 && networkContains(v6, parseIp("2001:db9::1") ?? fail("x"))).toBe(false);
    expect(parseNetwork("172.16.0.0/12") && networkContains(parseNetwork("172.16.0.0/12") ?? fail("x"), parseIp("172.31.255.255") ?? fail("x"))).toBe(true);
    for (const text of ["10.0.0.0/33", "10.0.0.0/", "10.0.0.0/-1", "2001:db8::/129", "nope/8"]) expect(parseNetwork(text)).toBeNull();
  });

  test("loopback listen addresses", () => {
    for (const host of ["127.0.0.1", "127.1.2.3", "::1", "[::1]", "localhost", "LOCALHOST", "::ffff:127.0.0.1"]) {
      expect(isLoopbackHost(host)).toBe(true);
    }
    for (const host of ["0.0.0.0", "::", "[::]", "203.0.113.7", "10.0.0.5", "2001:db8::1", "", "localhost.example.com", "console"]) {
      expect(isLoopbackHost(host)).toBe(false);
    }
  });
});

describe("client address", () => {
  const spoofed = new Headers({ "x-forwarded-for": "198.51.100.99" });

  test("without trusted proxies the peer is the key and a forwarded header is ignored", () => {
    expect(clientAddress("203.0.113.7", NO_TRUSTED_PROXIES, spoofed)).toBe("203.0.113.7");
    expect(clientAddress("::ffff:203.0.113.7", NO_TRUSTED_PROXIES, spoofed)).toBe("203.0.113.7");
    expect(clientAddress(undefined, NO_TRUSTED_PROXIES, spoofed)).toBeUndefined();
  });

  test("an untrusted peer cannot name the client", () => {
    expect(clientAddress("203.0.113.7", trust(["10.0.0.0/8"]), spoofed)).toBe("203.0.113.7");
  });

  test("a trusted peer names the client with the rightmost address", () => {
    const proxies = trust(["10.0.0.0/8"]);
    expect(clientAddress("10.0.0.2", proxies, spoofed)).toBe("198.51.100.99");
    const chain = new Headers({ "x-forwarded-for": "1.1.1.1, 192.0.2.5" });
    expect(clientAddress("10.0.0.2", proxies, chain)).toBe("192.0.2.5");
    const lines = new Headers();
    lines.append("x-forwarded-for", "1.1.1.1");
    lines.append("x-forwarded-for", "192.0.2.6");
    expect(clientAddress("10.0.0.2", proxies, lines)).toBe("192.0.2.6");
    expect(clientAddress("10.0.0.2", proxies, new Headers({ "x-forwarded-for": "[2001:db8::7]" }))).toBe("2001:db8:0:0:0:0:0:7");
  });

  test("a trusted peer with no header, a garbled rightmost value, or no configured header keeps the peer", () => {
    const proxies = trust(["10.0.0.0/8"]);
    expect(clientAddress("10.0.0.2", proxies, new Headers())).toBe("10.0.0.2");
    expect(clientAddress("10.0.0.2", proxies, new Headers({ "x-forwarded-for": "192.0.2.5, unknown" }))).toBe("10.0.0.2");
    expect(clientAddress("10.0.0.2", proxies, new Headers({ "x-forwarded-for": "192.0.2.5:4431" }))).toBe("10.0.0.2");
    expect(clientAddress("10.0.0.2", trust(["10.0.0.0/8"], null), spoofed)).toBe("10.0.0.2");
  });

  test("only the configured header is read", () => {
    const proxies = trust(["10.0.0.0/8"], "x-real-ip");
    expect(clientAddress("10.0.0.2", proxies, spoofed)).toBe("10.0.0.2");
    expect(clientAddress("10.0.0.2", proxies, new Headers({ "x-real-ip": "192.0.2.9" }))).toBe("192.0.2.9");
  });
});
