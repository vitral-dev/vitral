import type { ReactNode } from "react";
import { useConsoleLocale, useConsoleMessages } from "../../i18n/context";
import type { CloudLinkId } from "../../upsell/catalog";
import { cloudUrl } from "../../upsell/cloud-url";

export interface CloudLinkProps {
  /** Catalog id: picks the destination and the `utm_campaign` value. */
  feature: CloudLinkId;
  className?: string;
  /** Accessible name, when the visible text alone is ambiguous. "(opens in a new tab)" is appended. */
  label?: string;
  children: ReactNode;
}

/**
 * An outbound link to a catalog destination, in a new tab. `noreferrer`
 * keeps this console's address out of the request; the URL carries only
 * the UTM parameters `cloudUrl` adds.
 */
export function CloudLink({ feature, className, label, children }: CloudLinkProps) {
  const locale = useConsoleLocale();
  const t = useConsoleMessages().upsell;
  return (
    <a
      className={className}
      href={cloudUrl(feature, { locale })}
      target="_blank"
      rel="noopener noreferrer"
      aria-label={label === undefined ? undefined : `${label} ${t.newTab}`}
    >
      {children}
    </a>
  );
}
