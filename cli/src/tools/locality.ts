// Is the engine on this machine? Decided from the URL alone: a literal loopback address or
// `localhost` itself (no `*.localhost` subdomains). A name that merely resolves to 127.0.0.1 does not count, nor does 0.0.0.0, and
// nothing is resolved (no DNS lookup, so the answer cannot change between the check and the call).
//
// This is a guard against pointing a tool at the wrong engine, not a proof that the engine is a
// development one: an SSH tunnel or a port forward to a production engine looks local.

/** The hostname of a normalized engine URL, without the brackets of an IPv6 literal. */
export function hostOf(url: string): string {
  return new URL(url).hostname.replace(/^\[|\]$/g, "").toLowerCase();
}

export function isLoopbackHost(host: string): boolean {
  // Only the bare name: `foo.localhost` goes to DNS where the resolver does not special-case it (glibc
  // without systemd-resolved), and a resolver can point it anywhere.
  if (host === "localhost") return true;
  if (host === "::1") return true;
  // ::ffff:127.0.0.1, in either spelling WHATWG URL produces (dotted or hex groups).
  const mapped = /^::ffff:(?:(\d+)\.(\d+)\.(\d+)\.(\d+)|([0-9a-f]{1,4}):([0-9a-f]{1,4}))$/.exec(host);
  if (mapped !== null) {
    if (mapped[1] !== undefined) return Number(mapped[1]) === 127;
    return (Number.parseInt(mapped[5]!, 16) >> 8) === 127;
  }
  const v4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(host);
  if (v4 === null) return false;
  const parts = v4.slice(1).map(Number);
  return parts.every((n) => n <= 255) && parts[0] === 127;
}

export function isLocalUrl(url: string): boolean {
  return isLoopbackHost(hostOf(url));
}
