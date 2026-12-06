// A stand-in for the model: streams the canned screen of a sample request in small pieces, so the
// page renders it as it arrives. No random numbers: the same request streams the same way.
import type { Generate } from "../llm";
import { screenFor } from "./canned-screens";

export interface FakeLlmOptions {
  /** Characters per piece. */
  chunkChars?: number;
  /** Pause between pieces; 0 does not wait at all (tests). */
  delayMs?: number;
}

const sleep = (ms: number, signal?: AbortSignal) =>
  new Promise<void>((resolve, reject) => {
    const timer = setTimeout(resolve, ms);
    signal?.addEventListener("abort", () => {
      clearTimeout(timer);
      reject(signal.reason);
    }, { once: true });
  });

export function createFakeLlm({ chunkChars = 24, delayMs = 40 }: FakeLlmOptions = {}): Generate {
  return async (request, { signal, onText }) => {
    const screen = screenFor(request);
    for (let at = 0; at < screen.length; at += chunkChars) {
      signal?.throwIfAborted();
      if (delayMs > 0) await sleep(delayMs, signal);
      onText(screen.slice(at, at + chunkChars));
    }
  };
}
