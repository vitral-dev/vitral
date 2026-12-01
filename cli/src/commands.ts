// One deploy or codegen pass: bundle, lint the sources, call the engine, write the types.
import { readFileSync } from "node:fs";
import { isAbsolute, relative } from "node:path";

import { type Bundle, BundleError, bundleScenes, formatBundleMessage } from "./bundle.ts";
import { formatSharedGlobal, sharedGlobals } from "./globals.ts";
import type { Config } from "./config.ts";
import { EngineClient, EngineError, type EngineResult } from "./http.ts";
import { type Finding, formatFinding, lintSource } from "./lint.ts";
import { clip, type Reporter } from "./report.ts";
import { writeTypes } from "./types.ts";

export type Mode = "deploy" | "codegen";

/** `path` relative to `cwd` when it is inside it, otherwise absolute. */
export function displayPath(cwd: string, path: string): string {
  const rel = relative(cwd, path);
  if (rel === "") return ".";
  return rel.startsWith("..") || isAbsolute(rel) ? path : rel;
}

export interface Deps {
  client: Pick<EngineClient, "deploy" | "codegen">;
  bundle: (scenesDir: string, cwd: string) => Promise<Bundle>;
  writeTypes: (dir: string, types: { dataModel: string; api: string }) => string[];
  cwd: string;
}

export function defaultDeps(config: Config, cwd: string): Deps {
  return {
    client: new EngineClient(config.url, config.token),
    bundle: bundleScenes,
    writeTypes,
    cwd,
  };
}

const LINTED = /\.(ts|js|mts|mjs|cts|cjs|tsx|jsx)$/;

/**
 * Lints the sources the bundle includes. Paths in findings are relative to `cwd`. A file that
 * cannot be read or that trips the lint is skipped with a warning finding of its own.
 */
export function lintFiles(files: readonly string[], cwd: string): Finding[] {
  const findings: Finding[] = [];
  for (const path of files) {
    if (!LINTED.test(path) || path.endsWith(".d.ts")) continue;
    const file = displayPath(cwd, path);
    try {
      findings.push(...lintSource(file, readFileSync(path, "utf8")));
    } catch (err) {
      findings.push({
        file,
        line: 1,
        kind: "file",
        name: file,
        message: `access lint skipped this file: ${err instanceof Error ? err.message : String(err)}`,
      });
    }
  }
  return findings;
}

/** Top-level names one scene file uses from another without importing them (see globals.ts). */
export function sharedGlobalWarnings(entries: readonly string[], cwd: string): string[] {
  const files = [];
  for (const path of entries) {
    try {
      files.push({ file: displayPath(cwd, path), source: readFileSync(path, "utf8") });
    } catch {
      // Bundling just read it; a file deleted since then is the next save's business.
    }
  }
  return sharedGlobals(files).map(formatSharedGlobal);
}

export type Outcome =
  | { ok: true; result: EngineResult; bundle: Bundle; findings: Finding[]; written: string[] }
  | { ok: false; error: string; findings: Finding[] };

/** Formats any failure as the block printed in the terminal. */
export function describeError(err: unknown, mode: Mode): string {
  if (err instanceof BundleError) {
    if (err.messages.length === 0) return err.message;
    return [err.message, ...err.messages.map(formatBundleMessage)].join("\n");
  }
  if (err instanceof EngineError) {
    if (err.status === 0) return err.message;
    return `${mode} failed: HTTP ${err.status} ${err.code}\n${clip(err.message)}`;
  }
  return `${mode} failed: ${err instanceof Error ? err.message : String(err)}`;
}

/** Bundle, lint, call the engine, write the types. Never throws. */
export async function runOnce(mode: Mode, config: Config, deps: Deps, report: Reporter): Promise<Outcome> {
  let findings: Finding[] = [];
  try {
    const bundle = await deps.bundle(config.scenesDir, deps.cwd);
    // The lint warns and never blocks, like the engine's start-up lint.
    findings = lintFiles(bundle.inputs, deps.cwd);
    for (const finding of findings) report.warning(formatFinding(finding));
    for (const warning of sharedGlobalWarnings(bundle.entries, deps.cwd)) report.warning(warning);
    const result = mode === "deploy" ? await deps.client.deploy(bundle.js) : await deps.client.codegen(bundle.js);
    for (const warning of result.warnings) report.warning(`engine: ${warning}`);
    const written = deps.writeTypes(config.generatedDir, result);
    return { ok: true, result, bundle, findings, written };
  } catch (err) {
    return { ok: false, error: describeError(err, mode), findings };
  }
}

export function shortHash(sha256: string): string {
  return sha256.slice(0, 12);
}

function plural(n: number, word: string): string {
  return `${n} ${word}${n === 1 ? "" : "s"}`;
}

export function successLine(mode: Mode, outcome: Extract<Outcome, { ok: true }>, config: Config, cwd: string, ms?: number): string {
  const types = displayPath(cwd, config.generatedDir);
  const count = plural(outcome.result.functions.length, "function");
  const took = ms === undefined ? "" : ` in ${ms}ms`;
  if (mode === "deploy") return `deployed ${shortHash(outcome.result.sha256)} (${count})${took}, types in ${types}/`;
  return `types written to ${types}/ (${count}, not deployed)${took}`;
}
