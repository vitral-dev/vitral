import { describe, expect, test } from "bun:test";
import { FALLBACK_SCREEN, SAMPLES, screenFor } from "../src/fixtures/canned-screens";
import { createFakeLlm } from "../src/fixtures/fake-llm";
import { readEvents } from "../src/llm";

const stream = (parts: string[]) =>
  new ReadableStream<Uint8Array>({
    start(controller) {
      for (const part of parts) controller.enqueue(new TextEncoder().encode(part));
      controller.close();
    },
  });

describe("fake model", () => {
  const collect = async (request: string, options = { chunkChars: 7, delayMs: 0 }) => {
    const pieces: string[] = [];
    await createFakeLlm(options)(request, { onText: (piece) => void pieces.push(piece) });
    return pieces;
  };

  test("streams the canned screen of a sample, in pieces, the same every time", async () => {
    for (const sample of SAMPLES) {
      const first = await collect(sample.request);
      expect(first.length).toBeGreaterThan(3);
      expect(first.join("")).toBe(sample.screen);
      expect(await collect(sample.request)).toEqual(first);
    }
  });

  test("matches a sample whatever its case, spacing and final punctuation", async () => {
    expect(screenFor("  Deals   by stage with a FILTER by stage. ")).toBe(SAMPLES[0]!.screen);
  });

  test("answers any other request with the fallback screen that says what fixture mode knows", async () => {
    expect((await collect("something else")).join("")).toBe(FALLBACK_SCREEN);
    expect(FALLBACK_SCREEN).toContain("only the sample requests");
  });

  test("stops when told to", async () => {
    const controller = new AbortController();
    const seen: string[] = [];
    const run = createFakeLlm({ chunkChars: 5, delayMs: 0 })(SAMPLES[0]!.request, {
      signal: controller.signal,
      onText: (piece) => {
        seen.push(piece);
        controller.abort();
      },
    });
    await expect(run).rejects.toBeDefined();
    expect(seen).toHaveLength(1);
  });
});

describe("readEvents", () => {
  test("reads the proxy's pieces, even when a chunk cuts one in half", async () => {
    const seen: string[] = [];
    await readEvents(stream(['data: "ro', 'ot = Screen"\n\ndata: "(1)"\n\n', 'event: done\ndata: ""\n\n']), (text) => void seen.push(text));
    expect(seen).toEqual(["root = Screen", "(1)"]);
  });

  test("a stream that ends without `event: done` is not a finished answer", async () => {
    const seen: string[] = [];
    await expect(readEvents(stream(['data: "root = Screen(\\"A\\", ["\n\n']), (text) => void seen.push(text))).rejects.toThrow("The answer ended early.");
    expect(seen).toEqual(['root = Screen("A", [']);
    await expect(readEvents(stream([]), () => {})).rejects.toThrow("The answer ended early.");
  });

  test("throws the proxy's message on an error event", async () => {
    await expect(readEvents(stream(['data: "a"\n\nevent: error\ndata: "cut short"\n\n']), () => {})).rejects.toThrow("cut short");
  });
});
