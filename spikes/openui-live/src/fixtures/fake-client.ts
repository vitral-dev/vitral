// A stand-in for `VitralClient` with only what the page uses: `subscribe` (what `useQuery` calls)
// and the three auth reads (`useVitralAuth` and the app's sign-in notice). Rows come from
// ./crm-data. Like the real client, an answer arrives after `subscribe` returns, and a subscription
// hears again only when its result changed.
import type { Args, AuthState, Json } from "@vitral-dev/client";
import { CrmData } from "./crm-data";

interface Subscription {
  fn: string;
  args: Args;
  onResult: (result: Json, commit: number) => void;
  onError?: (message: string) => void;
  /** The last thing sent, to stay quiet when nothing changed. */
  last?: string;
}

const SIGNED_IN: AuthState = { isLoading: false, isAuthenticated: true };

export class FakeVitralClient {
  readonly data: CrmData;
  private subscriptions = new Set<Subscription>();
  private commit = 0;
  private timer: ReturnType<typeof setInterval> | undefined;
  private listeners = new Set<(running: boolean) => void>();

  constructor(data: CrmData = new CrmData()) {
    this.data = data;
  }

  subscribe(fn: string, args: Args, onResult: Subscription["onResult"], onError?: Subscription["onError"]): () => void {
    const subscription: Subscription = { fn, args, onResult, onError };
    this.subscriptions.add(subscription);
    queueMicrotask(() => this.deliver(subscription));
    return () => {
      this.subscriptions.delete(subscription);
    };
  }

  private deliver(subscription: Subscription): void {
    if (!this.subscriptions.has(subscription)) return;
    let json: string | undefined;
    let failure = "";
    try {
      json = JSON.stringify(this.data.read(subscription.fn, subscription.args));
    } catch (error) {
      failure = error instanceof Error ? error.message : String(error);
    }
    const signature = json ?? `error: ${failure}`;
    if (signature === subscription.last) return;
    subscription.last = signature;
    if (json !== undefined) subscription.onResult(JSON.parse(json) as Json, ++this.commit);
    else subscription.onError?.(failure);
  }

  /** Changes the data once (see `CrmData.step`) and tells the subscriptions whose result changed. */
  change(): void {
    this.data.step();
    for (const subscription of [...this.subscriptions]) this.deliver(subscription);
  }

  get running(): boolean {
    return this.timer !== undefined;
  }

  /** Changes the data every `everyMs` until `pause`. */
  start(everyMs: number): void {
    if (this.timer !== undefined) return;
    this.timer = setInterval(() => this.change(), everyMs);
    for (const listener of this.listeners) listener(true);
  }

  pause(): void {
    if (this.timer === undefined) return;
    clearInterval(this.timer);
    this.timer = undefined;
    for (const listener of this.listeners) listener(false);
  }

  onRunningChange(listener: (running: boolean) => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  getAuthState(): AuthState {
    return SIGNED_IN;
  }

  onAuthChange(_listener: (state: AuthState) => void): () => void {
    return () => {};
  }

  onAuthError(_listener: (message: string) => void): () => void {
    return () => {};
  }
}
