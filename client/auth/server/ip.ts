/** IPv4 as four decimal parts (no leading zeros) or an IPv6 literal. Anything else is not forwarded. */
export function isIpLiteral(value: unknown): value is string {
  if (typeof value !== "string" || value.length === 0 || value.length > 45) return false;
  if (/^\d{1,3}(\.\d{1,3}){3}$/.test(value)) {
    return value.split(".").every((part) => (part === "0" || !part.startsWith("0")) && Number(part) <= 255);
  }
  if (!value.includes(":") || !/^[0-9A-Fa-f:.]+$/.test(value)) return false;
  try {
    new URL(`http://[${value}]`);
    return true;
  } catch {
    return false;
  }
}
