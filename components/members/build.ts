// Generates the component's server entry, `server.ts`, as a byte-for-byte copy of the repository's
// scenes/members.ts: that file stays the only source (the SCENES_DIR copy path and its tests use it
// too). `server.ts` is gitignored and never edited by hand. The tests and scripts/sdk/pack.sh run
// this before they use the package.
//
//   bun components/members/build.ts
import { copyFileSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

/** The source of truth. */
export const SOURCE = fileURLToPath(new URL("../../scenes/members.ts", import.meta.url));
/** The generated server entry (component.js points at it). */
export const SERVER_ENTRY = fileURLToPath(new URL("./server.ts", import.meta.url));

/** Copies scenes/members.ts to server.ts and checks the copy. Returns the path written. */
export function buildServerEntry(): string {
  copyFileSync(SOURCE, SERVER_ENTRY);
  if (!readFileSync(SERVER_ENTRY).equals(readFileSync(SOURCE))) {
    throw new Error(`${SERVER_ENTRY}: not identical to ${SOURCE}`);
  }
  return SERVER_ENTRY;
}

if (process.argv[1] !== undefined && fileURLToPath(import.meta.url) === process.argv[1]) {
  console.log(`built ${buildServerEntry()} (copy of scenes/members.ts)`);
}
