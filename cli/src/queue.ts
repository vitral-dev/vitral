// The `vitral dev` deploy loop: one deploy at a time, never aborted, and at most one trailing
// deploy of the latest tree when saves arrive while one runs.

/**
 * Runs `task` on `trigger()`. While a run is in flight, any number of triggers collapse into a
 * single trailing run that starts after the current one finishes (it reads the tree then, so it
 * deploys the latest save). Runs never overlap and are never cancelled.
 */
export class DeployQueue {
  private running: Promise<void> | null = null;
  private pending = false;
  private waiters: (() => void)[] = [];

  constructor(private readonly task: () => Promise<void>) {}

  get busy(): boolean {
    return this.running !== null;
  }

  get queued(): boolean {
    return this.pending;
  }

  trigger(): void {
    if (this.running !== null) {
      this.pending = true;
      return;
    }
    this.running = this.loop();
  }

  /** Resolves once nothing runs and nothing is queued. */
  idle(): Promise<void> {
    if (this.running === null) return Promise.resolve();
    return new Promise((resolvePromise) => this.waiters.push(resolvePromise));
  }

  private async loop(): Promise<void> {
    do {
      this.pending = false;
      try {
        await this.task();
      } catch {
        // The task reports its own errors; the loop keeps going.
      }
    } while (this.pending);
    this.running = null;
    const waiters = this.waiters;
    this.waiters = [];
    for (const wake of waiters) wake();
  }
}

/** Calls `fn` once `ms` have passed without another `poke()`. */
export class Debouncer {
  private timer: ReturnType<typeof setTimeout> | null = null;

  constructor(
    private readonly ms: number,
    private readonly fn: () => void,
  ) {}

  poke(): void {
    if (this.timer !== null) clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      this.timer = null;
      this.fn();
    }, this.ms);
  }

  cancel(): void {
    if (this.timer !== null) clearTimeout(this.timer);
    this.timer = null;
  }
}
