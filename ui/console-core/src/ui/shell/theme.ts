/**
 * Theme: `dark` (default) or `light`, as `data-theme` on `<html>`.
 * Persisted in a plain cookie so the server renders the right theme on the
 * first paint. The cookie holds only the theme name.
 */

import { THEME_COOKIE } from "../../protocol";

export type Theme = "dark" | "light";

export function currentTheme(): Theme {
  return document.documentElement.getAttribute("data-theme") === "light" ? "light" : "dark";
}

export function applyTheme(theme: Theme): void {
  document.documentElement.setAttribute("data-theme", theme);
  const secure = window.location.protocol === "https:" ? "; Secure" : "";
  document.cookie = `${THEME_COOKIE}=${theme}; Path=/; Max-Age=31536000; SameSite=Strict${secure}`;
}
