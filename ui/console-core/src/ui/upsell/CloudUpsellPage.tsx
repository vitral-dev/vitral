import { en } from "../../i18n/en";
import { useConsoleMessages } from "../../i18n/context";
import type { ConsoleModule } from "../../registry";
import { CLOUD_FEATURE_IDS } from "../../upsell/catalog";
import { LockedFeatureCard } from "./LockedFeatureCard";
import { SeePlansLink, UpgradeToCloudLink } from "./UpgradeToCloudLink";

/** Module id of the "Vitral Cloud" section. */
export const CLOUD_UPSELL_MODULE_ID = "console:cloud";

/** The "Vitral Cloud" section: every hosted-only product as a locked card. */
export function CloudUpsellPage() {
  const t = useConsoleMessages().upsell;
  return (
    <div className="vc-page vc-page-cloud">
      <header className="vc-cloud-head">
        <h1>{t.title}</h1>
        <p className="vc-hint">{t.intro}</p>
      </header>
      <ul className="vc-cloud-grid" aria-label={t.listLabel}>
        {CLOUD_FEATURE_IDS.map((id) => (
          <li key={id}>
            <LockedFeatureCard feature={id} />
          </li>
        ))}
      </ul>
      <div className="vc-cloud-actions">
        <UpgradeToCloudLink />
        <SeePlansLink className="vc-button" />
      </div>
    </div>
  );
}

/**
 * The section as a console module. Register it only when the host turns the
 * upsell on (`ossModules({ upsell: true })` does). Last in the navigation.
 */
export function cloudUpsellModule(): ConsoleModule {
  return {
    id: CLOUD_UPSELL_MODULE_ID,
    title: en.upsell.title,
    path: "/cloud",
    order: 1000,
    render: () => <CloudUpsellPage />,
  };
}
