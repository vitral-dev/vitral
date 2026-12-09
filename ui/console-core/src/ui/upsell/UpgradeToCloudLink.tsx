import type { ReactNode } from "react";
import { useConsoleMessages } from "../../i18n/context";
import type { CloudLinkId } from "../../upsell/catalog";
import { CloudLink } from "./CloudLink";

export interface UpgradeToCloudLinkProps {
  /** Campaign of the link. Default `cloud` (the sign-up page). */
  feature?: CloudLinkId;
  /** Extra classes after the primary button classes. */
  className?: string;
  /** Accessible name, when "Try Vitral Cloud" alone is ambiguous. */
  label?: string;
  /** Visible text. Default: `upsell.tryCloud` ("Try Vitral Cloud"). */
  children?: ReactNode;
}

/** The primary "Try Vitral Cloud" call to action. */
export function UpgradeToCloudLink({ feature = "cloud", className, label, children }: UpgradeToCloudLinkProps) {
  const t = useConsoleMessages().upsell;
  return (
    <CloudLink feature={feature} className={`vc-button vc-button-primary vc-cloud-cta ${className ?? ""}`.trim()} label={label}>
      {children ?? t.tryCloud}
    </CloudLink>
  );
}

/** Catalog id of the plans page (also its `utm_campaign`). */
const PLANS: CloudLinkId = "plans";

/** The secondary "See plans" link. */
export function SeePlansLink({ className }: { className?: string }) {
  const t = useConsoleMessages().upsell;
  return (
    <CloudLink feature={PLANS} className={`vc-cloud-plans ${className ?? ""}`.trim()}>
      {t.seePlans}
    </CloudLink>
  );
}
