import { useConsoleMessages } from "../../i18n/context";
import { SeePlansLink, UpgradeToCloudLink } from "./UpgradeToCloudLink";

/** Sidebar footer links: "Try Vitral Cloud", then "See plans". */
export function CloudSidebarCta() {
  const t = useConsoleMessages().upsell;
  return (
    <div className="vc-sidebar-upsell" role="group" aria-label={t.sidebarLabel}>
      <UpgradeToCloudLink />
      <SeePlansLink />
    </div>
  );
}
