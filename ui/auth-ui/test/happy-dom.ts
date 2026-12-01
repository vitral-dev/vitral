import { GlobalRegistrator } from "@happy-dom/global-registrator";

// Bun's own fetch, captured before happy-dom replaces it. The real-engine test talks to the
// engine with this one: happy-dom's fetch would add its CORS and Origin behaviour in between.
// Happy-dom also replaces `AbortController`, and Bun's fetch rejects a happy-dom signal
// (`signal is not of type AbortSignal`), so an incoming signal is bridged to a native one.
const bunFetch: typeof fetch = globalThis.fetch.bind(globalThis);
const NativeAbortController = globalThis.AbortController;

export const nativeFetch = ((input: RequestInfo | URL, init?: RequestInit) => {
  const signal = init?.signal;
  if (!signal) return bunFetch(input, init);
  const bridge = new NativeAbortController();
  if (signal.aborted) bridge.abort();
  else signal.addEventListener("abort", () => bridge.abort(), { once: true });
  return bunFetch(input, { ...init, signal: bridge.signal });
}) as typeof fetch;

if (typeof document === "undefined") {
  GlobalRegistrator.register({ url: "http://localhost/" });
}
