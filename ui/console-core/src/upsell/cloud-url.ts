/**
 * Outbound "Vitral Cloud" links. The only thing added to a catalog
 * destination is three UTM query parameters; the console sends nothing else
 * anywhere (no request, no beacon, no identifier).
 */

import { CLOUD_LINKS, type CloudLinkEntry, type CloudLinkId } from "./catalog";

export const CLOUD_UTM_SOURCE = "console";
export const CLOUD_UTM_MEDIUM = "upgrade_link";

export interface CloudUrlOptions {
  /** BCP 47 tag (`es`, `es-MX`, `en`). A language with its own page gets it; any other gets the default. */
  locale?: string;
}

export function isCloudLinkId(value: unknown): value is CloudLinkId {
  return typeof value === "string" && Object.prototype.hasOwnProperty.call(CLOUD_LINKS, value);
}

/**
 * The catalog URL for `feature` with
 * `utm_source=console&utm_medium=upgrade_link&utm_campaign=<feature>`,
 * placed before any `#fragment`. Throws for an id that is not in the catalog.
 */
export function cloudUrl(feature: CloudLinkId, options: CloudUrlOptions = {}): string {
  if (!isCloudLinkId(feature)) throw new Error(`not a Vitral Cloud link: ${JSON.stringify(feature)}`);
  const destination = localized(CLOUD_LINKS[feature], options.locale);
  const hash = destination.indexOf("#");
  const base = hash === -1 ? destination : destination.slice(0, hash);
  const fragment = hash === -1 ? "" : destination.slice(hash);
  const query = new URLSearchParams({ utm_source: CLOUD_UTM_SOURCE, utm_medium: CLOUD_UTM_MEDIUM, utm_campaign: feature }).toString();
  return `${base}${base.includes("?") ? "&" : "?"}${query}${fragment}`;
}

function localized(entry: CloudLinkEntry, locale: string | undefined): string {
  const language = locale?.trim().split(/[-_]/)[0]?.toLowerCase() ?? "";
  const byLanguage = entry.urlByLanguage;
  if (language !== "" && byLanguage && Object.prototype.hasOwnProperty.call(byLanguage, language)) return byLanguage[language]!;
  return entry.url;
}
