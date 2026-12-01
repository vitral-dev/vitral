/**
 * A DOM for the React tests. Import it first in a test file that renders.
 *
 * `bun test` runs every file in one process, so this registration is
 * visible to the server tests too. Happy-dom replaces `Request`,
 * `Response`, `Headers`, and `fetch` with its own classes; the console
 * server is written against the runtime's Web APIs, so those are put back
 * right after registration. The DOM (`window`, `document`, `Event`, …)
 * stays happy-dom's.
 */

import { GlobalRegistrator } from "@happy-dom/global-registrator";

const VIEWPORT_WIDTH = 1400;
const VIEWPORT_HEIGHT = 700;

const RUNTIME_GLOBALS = [
  "fetch",
  "Request",
  "Response",
  "Headers",
  "AbortController",
  "AbortSignal",
  "Blob",
  "FormData",
  "ReadableStream",
  "WritableStream",
  "TransformStream",
  "TextEncoder",
  "TextDecoder",
  "URL",
  "URLSearchParams",
] as const;

if (typeof document === "undefined") {
  const saved = new Map<string, unknown>();
  for (const name of RUNTIME_GLOBALS) saved.set(name, (globalThis as Record<string, unknown>)[name]);
  GlobalRegistrator.register({ url: "http://localhost/", width: VIEWPORT_WIDTH, height: VIEWPORT_HEIGHT });
  for (const [name, value] of saved) {
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true, enumerable: false });
  }
}

// The grid measures its viewport before paint. Happy-dom reports 0, which
// virtualizes every column away; a fixed box keeps the grid renderable.
class FixedResizeObserver {
  constructor(private readonly callback: ResizeObserverCallback) {}

  observe(target: Element): void {
    const box = { inlineSize: VIEWPORT_WIDTH, blockSize: VIEWPORT_HEIGHT };
    const rect = {
      x: 0,
      y: 0,
      top: 0,
      left: 0,
      right: VIEWPORT_WIDTH,
      bottom: VIEWPORT_HEIGHT,
      width: VIEWPORT_WIDTH,
      height: VIEWPORT_HEIGHT,
      toJSON: () => ({}),
    };
    const entry = { target, contentBoxSize: [box], borderBoxSize: [box], devicePixelContentBoxSize: [box], contentRect: rect };
    this.callback([entry as unknown as ResizeObserverEntry], this as unknown as ResizeObserver);
  }

  unobserve(): void {}

  disconnect(): void {}
}

globalThis.ResizeObserver = FixedResizeObserver as unknown as typeof ResizeObserver;

for (const [prop, fallback] of [
  ["clientWidth", VIEWPORT_WIDTH],
  ["clientHeight", VIEWPORT_HEIGHT],
  ["offsetWidth", VIEWPORT_WIDTH],
  ["offsetHeight", VIEWPORT_HEIGHT],
] as const) {
  const previous = Object.getOwnPropertyDescriptor(HTMLElement.prototype, prop);
  Object.defineProperty(HTMLElement.prototype, prop, {
    configurable: true,
    get() {
      const value = previous?.get ? Number(previous.get.call(this)) : 0;
      return Math.max(Number.isFinite(value) && value > 0 ? value : 0, fallback);
    },
  });
}
