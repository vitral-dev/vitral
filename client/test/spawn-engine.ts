import { existsSync } from "node:fs";
import { resolve } from "node:path";
import { spawn, type ChildProcess, type SpawnOptions } from "node:child_process";

export const repoRoot = resolve(import.meta.dir, "../..");

/** `target/debug/vitral`, honoring `CARGO_TARGET_DIR`. Null if it has not been built yet. */
export function vitralDebugBin(): string | null {
  const targetDir = process.env.CARGO_TARGET_DIR || resolve(repoRoot, "target");
  const bin = resolve(targetDir, "debug", "vitral");
  return existsSync(bin) ? bin : null;
}

/**
 * Start the engine from the already-built debug binary. `cargo run --quiet` is only a fallback:
 * after `cargo test` it can relink for a minute with no output, and the bun tests miss the
 * "vitral on ws://" line.
 */
export function spawnVitral(args: string[], options: SpawnOptions): ChildProcess {
  const bin = vitralDebugBin();
  if (bin) return spawn(bin, args, options);
  return spawn(
    "cargo",
    ["run", "--quiet", "--bin", "vitral", ...(args.length ? ["--", ...args] : [])],
    options,
  );
}

export function engineStartTimeoutMs(): number {
  return vitralDebugBin() ? 60_000 : 120_000;
}
