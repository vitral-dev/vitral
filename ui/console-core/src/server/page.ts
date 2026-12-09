/**
 * The single HTML page and the built assets.
 *
 * The page holds no session data: no token, no user, nothing from the
 * cookie. The only per-request value is the theme (`dark` or `light`), read
 * from a plain theme cookie so the first paint has the right colors without
 * an inline script. The host may add one setting: a meta tag that turns on
 * the Vitral Cloud links.
 */

import { CLOUD_UPSELL_META, THEME_COOKIE } from "../protocol";
import { readCookie } from "./session";

export { THEME_COOKIE };
export type Theme = "dark" | "light";

/** Where the host finds built files (`dist/` from `scripts/build.ts`). */
export interface AssetSource {
  /** A file under `/assets/`, by plain file name. `null` when missing. */
  asset(name: string): Promise<Response | null>;
  /** `/favicon.svg`, or `null`. */
  favicon(): Promise<Response | null>;
}

export const ENTRY_SCRIPT = "/assets/main.js";
export const ENTRY_STYLE = "/assets/main.css";
/** react-data-grid's own stylesheet, copied unchanged by the build. */
export const GRID_STYLE = "/assets/grid.css";

export function themeFrom(request: Request): Theme {
  return readCookie(request.headers.get("cookie"), THEME_COOKIE) === "light" ? "light" : "dark";
}

export interface PageOptions {
  /** Add the `CLOUD_UPSELL_META` tag. Default `false`. */
  upsell?: boolean;
}

export function renderPage(theme: Theme, options: PageOptions = {}): string {
  return [
    "<!doctype html>",
    `<html lang="en" data-theme="${theme}">`,
    "<head>",
    '<meta charset="utf-8">',
    '<meta name="viewport" content="width=device-width, initial-scale=1">',
    '<meta name="robots" content="noindex, nofollow">',
    ...(options.upsell === true ? [`<meta name="${CLOUD_UPSELL_META}" content="on">`] : []),
    "<title>Vitral console</title>",
    '<link rel="icon" href="/favicon.svg" type="image/svg+xml">',
    `<link rel="stylesheet" href="${GRID_STYLE}">`,
    `<link rel="stylesheet" href="${ENTRY_STYLE}">`,
    "</head>",
    "<body>",
    '<div id="root"></div>',
    `<script type="module" src="${ENTRY_SCRIPT}"></script>`,
    "</body>",
    "</html>",
  ].join("\n");
}

const CONTENT_TYPES: Record<string, string> = {
  js: "text/javascript; charset=utf-8",
  css: "text/css; charset=utf-8",
  map: "application/json; charset=utf-8",
  svg: "image/svg+xml",
  woff2: "font/woff2",
  txt: "text/plain; charset=utf-8",
};

/** Plain file names only: no directories, no dot files. */
export function isAssetName(name: string): boolean {
  return /^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(name) && !name.includes("..") && contentTypeFor(name) !== null;
}

export function contentTypeFor(name: string): string | null {
  const extension = name.slice(name.lastIndexOf(".") + 1).toLowerCase();
  return CONTENT_TYPES[extension] ?? null;
}

/** An asset source with nothing in it (tests, or a host that serves assets elsewhere). */
export const emptyAssets: AssetSource = {
  asset: async () => null,
  favicon: async () => null,
};
