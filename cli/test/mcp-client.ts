import { PassThrough } from "node:stream";

import { startMcp } from "../src/mcp.ts";
import { type Policy } from "../src/tools/safety.ts";
import { fakeEngine, settings } from "./fake-engine.ts";

export interface Message {
  jsonrpc: "2.0";
  id?: number;
  result?: any;
  error?: { code: number; message: string };
}

/** A client for the server under test: newline-delimited JSON-RPC over two streams. */
export class Client {
  readonly stdin = new PassThrough();
  readonly stdout = new PassThrough();
  readonly raw: string[] = [];
  readonly stderr: string[] = [];
  private buffer = "";
  private nextId = 1;
  private waiting = new Map<number, (m: Message) => void>();
  done: Promise<number>;
  stop!: () => void;

  constructor(options: { policy?: Partial<Policy>; url?: string; engine?: ReturnType<typeof fakeEngine> } = {}) {
    this.stdout.on("data", (chunk: Buffer) => {
      this.buffer += chunk.toString();
      for (let i = this.buffer.indexOf("\n"); i >= 0; i = this.buffer.indexOf("\n")) {
        const line = this.buffer.slice(0, i);
        this.buffer = this.buffer.slice(i + 1);
        this.raw.push(line);
        const message = JSON.parse(line) as Message;
        if (message.id !== undefined) this.waiting.get(message.id)?.(message);
      }
    });
    const stop = new Promise<void>((resolvePromise) => {
      this.stop = resolvePromise;
    });
    const engine = options.engine ?? fakeEngine();
    this.done = startMcp({
      runtime: {
        // Key management is ON unless the test says `allowKeyManagement: false`: the helper's default
        // serves the whole registry (parity.test.ts compares the listing with `TOOL_NAMES`). The
        // product's default is off; the tests that cover it pass `allowKeyManagement: false`.
        settings: settings({ ...(options.url === undefined ? {} : { url: options.url }), policy: { allowKeyManagement: true, ...options.policy } }),
        transport: engine.transport,
        // Given, so a test can show that a refused `follow` never reaches it either.
        streamTransport: engine.stream,
      },
      stdin: this.stdin,
      stdout: this.stdout,
      stderr: { write: (text: string) => this.stderr.push(text) > 0 },
      stop,
    });
  }

  request(method: string, params: unknown = {}): Promise<Message> {
    const id = this.nextId++;
    const answer = new Promise<Message>((resolvePromise, reject) => {
      this.waiting.set(id, resolvePromise);
      setTimeout(() => reject(new Error(`no answer to ${method}`)), 5000);
    });
    this.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
    return answer;
  }

  async start(): Promise<Message> {
    const init = await this.request("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "test", version: "1" } });
    this.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" })}\n`);
    return init;
  }

  async call(name: string, args: unknown = {}): Promise<{ text: string; isError: boolean; message: Message }> {
    const message = await this.request("tools/call", { name, arguments: args });
    const content = message.result?.content?.[0]?.text ?? message.error?.message ?? "";
    return { text: content, isError: message.result?.isError === true || message.error !== undefined, message };
  }

  async tools(): Promise<any[]> {
    return (await this.request("tools/list")).result.tools;
  }

  async close(): Promise<number> {
    this.stdin.end();
    return this.done;
  }
}

