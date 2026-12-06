// How the page asks for a screen. Both modes fill the same shape: the request goes in, the
// OpenUI Lang comes out in pieces through `onText`.

export interface GenerateOptions {
  signal?: AbortSignal;
  /** Called with each piece of text, in order. */
  onText: (text: string) => void;
}

export type Generate = (request: string, options: GenerateOptions) => Promise<void>;

/** What the proxy accepts and what it answers with (see server/llm-proxy.mjs). */
export const GENERATE_PATH = "/api/generate";

/** What the page says when the answer stops before `event: done`. */
export const EARLY_END = "The answer ended early.";

/**
 * Reads the proxy's answer: server-sent events, `data: <json string>` per piece, `event: error` or
 * `event: done` to end. An `event: error`, or a stream that closes without either, throws. The pieces
 * that came before the throw have already gone to `onText`; this function does not take them back.
 * The page keeps them on screen and marks the screen incomplete (src/App.tsx).
 */
export async function readEvents(body: ReadableStream<Uint8Array>, onText: (text: string) => void): Promise<void> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { value, done } = await reader.read();
    buffer += decoder.decode(value, { stream: !done });
    let end = buffer.indexOf("\n\n");
    while (end !== -1) {
      const block = buffer.slice(0, end);
      buffer = buffer.slice(end + 2);
      const event = /^event: (.*)$/m.exec(block)?.[1];
      const data = /^data: (.*)$/m.exec(block)?.[1];
      const payload = data === undefined ? "" : (JSON.parse(data) as string);
      if (event === "error") throw new Error(payload);
      if (event === "done") return;
      if (payload !== "") onText(payload);
      end = buffer.indexOf("\n\n");
    }
    if (done) throw new Error(EARLY_END);
  }
}

/** Live mode: the proxy on this machine (Vite forwards /api/generate to it). */
export const proxyGenerate: Generate = async (request, { signal, onText }) => {
  const response = await fetch(GENERATE_PATH, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ request }),
    signal,
  });
  if (!response.ok || response.body === null) {
    const message = await response.json().then((body: { error?: string }) => body.error, () => undefined);
    throw new Error(message ?? `The model proxy answered ${response.status}.`);
  }
  await readEvents(response.body, onText);
};
