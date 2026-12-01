/**
 * Module registry: the extension point of the console.
 *
 * The console is a list of modules. Navigation and routes are derived from
 * that list; nothing else in the shell names a screen. The self-host build
 * registers the open modules (`./oss`). Another host (for example a managed
 * edition) calls `createConsole` with those modules plus its own, using a
 * prefixed id such as `"acme:reports"`. This file imports no screen and no
 * runtime React, so a server can read it too.
 */

import type { ReactNode } from "react";

/**
 * Capabilities of the open console. `data-browser`, `logs`, `env`, `keys`,
 * `sql-readers`, and `metrics` ship today; the other ids are reserved for
 * later screens so hosts can plan around them.
 */
export const OSS_CAPABILITY_IDS = [
  "data-browser",
  "logs",
  "schema",
  "functions",
  "env",
  "keys",
  "sql-readers",
  "auth-admin",
  "backups-local",
  "metrics",
] as const;

export type OssCapabilityId = (typeof OSS_CAPABILITY_IDS)[number];

/** A module from another package. The prefix names its owner: `"<owner>:<name>"`. */
export type ExtensionModuleId = `${string}:${string}`;

export type ConsoleModuleId = OssCapabilityId | ExtensionModuleId;

export interface NavigateOptions {
  replace?: boolean;
}

/** What a module page receives from the shell. */
export interface ModuleRenderContext {
  /** Current path, e.g. `/data`. */
  pathname: string;
  /** Current query string including `?`, or `""`. */
  search: string;
  navigate(to: string, options?: NavigateOptions): void;
}

export interface ConsoleModule {
  id: ConsoleModuleId;
  /** Navigation label and page title. */
  title: string;
  /** Mount path. The module also owns every path below it. */
  path: string;
  /** Show in the side navigation. Default `true`. */
  nav?: boolean;
  /** Lower sorts first in the navigation. Ties keep registration order. */
  order?: number;
  render: (context: ModuleRenderContext) => ReactNode;
}

export interface ConsoleDefinition {
  /** Every module, in registration order. */
  readonly modules: readonly ConsoleModule[];
  /** Navigation entries, sorted. */
  readonly nav: readonly ConsoleModule[];
  /** Where `/` goes: the first navigation entry, or the first module. */
  readonly home: string | null;
  /** The module that owns `pathname` (longest matching path), or `null`. */
  resolve(pathname: string): ConsoleModule | null;
  has(id: ConsoleModuleId): boolean;
}

export interface CreateConsoleOptions {
  modules: readonly ConsoleModule[];
}

/** Paths the host serves itself. A module cannot mount on or below them. */
export const RESERVED_PATHS = ["/login", "/api", "/assets", "/favicon.svg", "/healthz"] as const;

const OSS_ID_SET: ReadonlySet<string> = new Set(OSS_CAPABILITY_IDS);
const EXTENSION_ID = /^[a-z][a-z0-9-]*:[a-z][a-z0-9-]*$/;
const MODULE_PATH = /^\/[a-z0-9][a-z0-9-]*(\/[a-z0-9][a-z0-9-]*)*$/;

export function isOssCapabilityId(value: string): value is OssCapabilityId {
  return OSS_ID_SET.has(value);
}

export function isConsoleModuleId(value: string): value is ConsoleModuleId {
  return isOssCapabilityId(value) || EXTENSION_ID.test(value);
}

export class ConsoleRegistryError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ConsoleRegistryError";
  }
}

export function createConsole(options: CreateConsoleOptions): ConsoleDefinition {
  const modules = [...options.modules];
  const ids = new Set<string>();
  const paths = new Set<string>();
  for (const module of modules) {
    if (!isConsoleModuleId(module.id)) {
      throw new ConsoleRegistryError(`module id "${module.id}" is neither an open capability id nor "<owner>:<name>"`);
    }
    if (ids.has(module.id)) throw new ConsoleRegistryError(`duplicate module id "${module.id}"`);
    if (!MODULE_PATH.test(module.path)) {
      throw new ConsoleRegistryError(`module "${module.id}" has an invalid path "${module.path}"`);
    }
    if (RESERVED_PATHS.some((reserved) => owns(reserved, module.path) || owns(module.path, reserved))) {
      throw new ConsoleRegistryError(`module "${module.id}" uses a reserved path "${module.path}"`);
    }
    if (paths.has(module.path)) throw new ConsoleRegistryError(`duplicate module path "${module.path}"`);
    if (module.title.trim().length === 0) throw new ConsoleRegistryError(`module "${module.id}" has no title`);
    ids.add(module.id);
    paths.add(module.path);
  }

  const nav = modules
    .map((module, index) => ({ module, index }))
    .filter(({ module }) => module.nav !== false)
    .sort((a, b) => (a.module.order ?? 0) - (b.module.order ?? 0) || a.index - b.index)
    .map(({ module }) => module);

  const byLength = [...modules].sort((a, b) => b.path.length - a.path.length);

  return {
    modules,
    nav,
    home: nav[0]?.path ?? modules[0]?.path ?? null,
    resolve(pathname) {
      return byLength.find((module) => owns(module.path, pathname)) ?? null;
    },
    has(id) {
      return ids.has(id);
    },
  };
}

/** True when `pathname` is `base` or below it. */
function owns(base: string, pathname: string): boolean {
  return pathname === base || pathname.startsWith(`${base}/`);
}
