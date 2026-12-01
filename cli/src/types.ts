// Writes the generated types the engine returns: `dataModel.d.ts` and `api.d.ts`. Only those two
// files are touched; anything else in the directory stays.
import { mkdirSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";

export const TYPE_FILES = ["dataModel.d.ts", "api.d.ts"] as const;

export interface GeneratedTypes {
  dataModel: string;
  api: string;
}

/** Each file is written to a temporary name and renamed, so an editor never reads half of it. */
function writeAtomic(path: string, text: string): void {
  const temp = `${path}.${process.pid}.tmp`;
  writeFileSync(temp, text);
  renameSync(temp, path);
}

/** Writes both files into `dir` (created if needed). Returns their paths. */
export function writeTypes(dir: string, types: GeneratedTypes): string[] {
  mkdirSync(dir, { recursive: true });
  const dataModel = join(dir, "dataModel.d.ts");
  const api = join(dir, "api.d.ts");
  writeAtomic(dataModel, types.dataModel);
  writeAtomic(api, types.api);
  return [dataModel, api];
}
