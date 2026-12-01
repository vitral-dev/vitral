/** Cross-tab notice. Never carries tokens: the receiver re-reads storage. */
export type SyncMessage = {
  v: 1;
  kind: "changed" | "signedIn" | "signedOut";
  from: string;
  sessionId?: string;
};

export interface SyncChannel {
  post(m: SyncMessage): void;
  subscribe(l: (m: SyncMessage) => void): () => void;
  close(): void;
}

interface ChannelLike {
  postMessage(message: unknown): void;
  addEventListener(type: "message", listener: (event: MessageEvent) => void): void;
  removeEventListener(type: "message", listener: (event: MessageEvent) => void): void;
  close(): void;
}

type ChannelCtor = new (name: string) => ChannelLike;

const KINDS = new Set(["changed", "signedIn", "signedOut"]);

/** Only accepts the exact shape of `SyncMessage`; extra fields are dropped. */
export function parseSyncMessage(data: unknown): SyncMessage | null {
  if (!data || typeof data !== "object" || Array.isArray(data)) return null;
  const m = data as Record<string, unknown>;
  if (m.v !== 1 || typeof m.kind !== "string" || !KINDS.has(m.kind) || typeof m.from !== "string") return null;
  const out: SyncMessage = { v: 1, kind: m.kind as SyncMessage["kind"], from: m.from };
  if (typeof m.sessionId === "string") out.sessionId = m.sessionId;
  return out;
}

/**
 * `BroadcastChannel(name)`. Also reaches other instances in the same tab, which the
 * `storage` event does not see. Without `BroadcastChannel` (Safari < 15.4), null.
 */
export function broadcastSync(name: string, BC?: ChannelCtor | typeof BroadcastChannel): SyncChannel | null {
  const Ctor = (BC ?? (globalThis as { BroadcastChannel?: ChannelCtor }).BroadcastChannel) as ChannelCtor | undefined;
  if (typeof Ctor !== "function") return null;
  let channel: ChannelLike;
  try {
    channel = new Ctor(name);
  } catch {
    return null;
  }
  const listeners = new Map<(m: SyncMessage) => void, (event: MessageEvent) => void>();
  let closed = false;
  return {
    post(m) {
      if (closed) return;
      try {
        channel.postMessage({ v: 1, kind: m.kind, from: m.from, ...(m.sessionId ? { sessionId: m.sessionId } : {}) });
      } catch {
        // A channel closed on the other end does not break the sender.
      }
    },
    subscribe(l) {
      const wrapped = (event: MessageEvent) => {
        const m = parseSyncMessage(event.data);
        if (m) l(m);
      };
      listeners.set(l, wrapped);
      channel.addEventListener("message", wrapped);
      return () => {
        const w = listeners.get(l);
        if (w) channel.removeEventListener("message", w);
        listeners.delete(l);
      };
    },
    close() {
      if (closed) return;
      closed = true;
      for (const w of listeners.values()) channel.removeEventListener("message", w);
      listeners.clear();
      channel.close();
    },
  };
}
