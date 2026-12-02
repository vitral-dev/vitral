// Base64 by hand: scenes have no atob or Buffer. Standard alphabet with padding, as OpenAI sends it.
const BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const BASE64_INDEX = new Int8Array(128).fill(-1);
for (let i = 0; i < BASE64.length; i++) BASE64_INDEX[BASE64.charCodeAt(i)] = i;

export function base64Bytes(text: string): Uint8Array | undefined {
  const length = text.length;
  if (length === 0 || length % 4 !== 0) return undefined;
  let padding = 0;
  if (text.charCodeAt(length - 1) === 61) padding = text.charCodeAt(length - 2) === 61 ? 2 : 1;
  const out = new Uint8Array((length / 4) * 3 - padding);
  let written = 0;
  for (let i = 0; i < length; i += 4) {
    let group = 0;
    for (let j = 0; j < 4; j++) {
      const code = text.charCodeAt(i + j);
      let sextet = 0;
      if (code === 61 && i + j >= length - padding) sextet = 0;
      else if (code < 128 && BASE64_INDEX[code]! >= 0) sextet = BASE64_INDEX[code]!;
      else return undefined;
      group = (group << 6) | sextet;
    }
    for (let shift = 16; shift >= 0 && written < out.length; shift -= 8) out[written++] = (group >> shift) & 255;
  }
  return out;
}

/**
 * Little-endian float32 values of a base64 string, as plain numbers. Each one is printed with 9
 * significant digits, enough to give back the same float32 (`Math.fround` of the number is the
 * value that came on the wire) and about 13 bytes in JSON instead of the 20 or more of a float32
 * widened to a double: it matters for the hook's arguments and for the documents the app stores.
 */
export function decodeFloat32(text: string): number[] | undefined {
  const bytes = base64Bytes(text);
  if (bytes === undefined || bytes.length === 0 || bytes.length % 4 !== 0) return undefined;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const out: number[] = [];
  for (let at = 0; at < bytes.length; at += 4) {
    const value = view.getFloat32(at, true);
    if (!Number.isFinite(value)) return undefined;
    out.push(Number(value.toPrecision(9)));
  }
  return out;
}
