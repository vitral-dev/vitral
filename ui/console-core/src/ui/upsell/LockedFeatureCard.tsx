import { format, useConsoleMessages } from "../../i18n/context";
import { cloudFeature, type CloudFeatureId } from "../../upsell/catalog";
import { CloudLink } from "./CloudLink";
import { UpgradeToCloudLink } from "./UpgradeToCloudLink";

export interface LockedFeatureCardProps {
  feature: CloudFeatureId;
}

/** A product that is only on Vitral Cloud: its name, one generic line, a badge, and a link out. */
export function LockedFeatureCard({ feature }: LockedFeatureCardProps) {
  const t = useConsoleMessages().upsell;
  const entry = cloudFeature(feature);
  return (
    <article className="vc-cloud-card" data-feature={entry.id}>
      <div className="vc-cloud-card-head">
        <h2>{entry.name}</h2>
        <span className="vc-cloud-badge">{t.available}</span>
      </div>
      <p className="vc-cloud-card-text">{t.features[entry.copy]}</p>
      {entry.kind === "docs" ? (
        <CloudLink feature={entry.id} className="vc-cloud-card-link" label={format(t.docsLabel, { name: entry.name })}>
          {t.docs}
        </CloudLink>
      ) : (
        <UpgradeToCloudLink feature={entry.id} label={format(t.tryCloudLabel, { name: entry.name })} />
      )}
    </article>
  );
}
