import { GlobalRegistrator } from "@happy-dom/global-registrator";

// The grid measures its viewport before paint. Happy-dom reports 0, which
// virtualizes every column away. A fixed box keeps the read UI testable.
const VIEWPORT_WIDTH = 1400;
const VIEWPORT_HEIGHT = 700;

if (typeof document === "undefined") {
  GlobalRegistrator.register({
    url: "http://localhost/",
    width: VIEWPORT_WIDTH,
    height: VIEWPORT_HEIGHT,
  });
}

class FixedResizeObserver {
  constructor(private readonly callback: ResizeObserverCallback) {}

  observe(target: Element): void {
    const box = { inlineSize: VIEWPORT_WIDTH, blockSize: VIEWPORT_HEIGHT };
    this.callback(
      [
        {
          target,
          contentBoxSize: [box],
          borderBoxSize: [box],
          devicePixelContentBoxSize: [box],
          contentRect: {
            x: 0,
            y: 0,
            top: 0,
            left: 0,
            right: VIEWPORT_WIDTH,
            bottom: VIEWPORT_HEIGHT,
            width: VIEWPORT_WIDTH,
            height: VIEWPORT_HEIGHT,
            toJSON() {
              return {};
            },
          },
        } as ResizeObserverEntry,
      ],
      this,
    );
  }

  unobserve(): void {}

  disconnect(): void {}
}

globalThis.ResizeObserver = FixedResizeObserver as unknown as typeof ResizeObserver;

const proto = HTMLElement.prototype;
for (const [prop, fallback] of [
  ["clientWidth", VIEWPORT_WIDTH],
  ["clientHeight", VIEWPORT_HEIGHT],
  ["offsetWidth", VIEWPORT_WIDTH],
  ["offsetHeight", VIEWPORT_HEIGHT],
] as const) {
  const previous = Object.getOwnPropertyDescriptor(proto, prop);
  Object.defineProperty(proto, prop, {
    configurable: true,
    get() {
      const value = previous?.get ? Number(previous.get.call(this)) : 0;
      const native = Number.isFinite(value) && value > 0 ? value : 0;
      // Happy-dom sometimes reports a small positive width. Column virtualization
      // then hides every column past `id`. The read UI tests need the full grid.
      return Math.max(native, fallback);
    },
  });
}
