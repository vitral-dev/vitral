/**
 * Products that exist only on the hosted Vitral Cloud, and every outbound
 * destination the console's "Vitral Cloud" links may use.
 *
 * This is the only file of this package that names those products (the
 * frontier test enforces it). It has no imports so that it stays a plain
 * list: the console's text, the links, and the tests read from it. Link
 * text and descriptions live in the message catalog (`upsell` section)
 * under each entry's `copy` key; product names are not translated.
 */

/** Sign up for Vitral Cloud. */
export const CLOUD_SIGNUP_URL = "https://app.vitral.dev/signup";
/** Plans on the Vitral site, English. */
export const CLOUD_PLANS_URL = "https://vitral.dev/#plans";
/** Plans on the Vitral site, Spanish. */
export const CLOUD_PLANS_URL_ES = "https://vitral.dev/es/#plans";

/** Hosted-only products, in the order the "Vitral Cloud" section lists them. */
export const CLOUD_FEATURE_IDS = ["whatsapp-api", "channels", "knowledge", "si-gateway", "connected-flows"] as const;
export type CloudFeatureId = (typeof CLOUD_FEATURE_IDS)[number];

/** General links that are not about one product. */
export const CLOUD_GENERAL_LINK_IDS = ["cloud", "plans"] as const;
export type CloudGeneralLinkId = (typeof CLOUD_GENERAL_LINK_IDS)[number];

/** Every id `cloudUrl` accepts. It is also the `utm_campaign` value. */
export type CloudLinkId = CloudFeatureId | CloudGeneralLinkId;

/** Key of a product's description in the message catalog (`upsell.features`). */
export type CloudFeatureCopyKey = "messaging" | "channels" | "content" | "gateway" | "flows";

export interface CloudLinkEntry {
  /** Where the link goes. */
  readonly url: string;
  /** Same destination for another language, by lowercase primary language subtag (`es`). */
  readonly urlByLanguage?: Readonly<Record<string, string>>;
  /** `docs`: a documentation page; `signup`: the sign-up page; `plans`: the plans page. */
  readonly kind: "docs" | "signup" | "plans";
}

export interface CloudFeature extends CloudLinkEntry {
  readonly id: CloudFeatureId;
  /** Product name, shown as is in every language. */
  readonly name: string;
  readonly copy: CloudFeatureCopyKey;
}

export const CLOUD_FEATURES: readonly CloudFeature[] = Object.freeze([
  Object.freeze({ id: "whatsapp-api", name: "WhatsApp API", copy: "messaging", kind: "docs", url: "https://docs.vitral.dev/whatsapp/" } as const),
  Object.freeze({ id: "channels", name: "Channels", copy: "channels", kind: "docs", url: "https://docs.vitral.dev/channels/" } as const),
  Object.freeze({ id: "knowledge", name: "Knowledge", copy: "content", kind: "signup", url: CLOUD_SIGNUP_URL } as const),
  Object.freeze({ id: "si-gateway", name: "SI Gateway", copy: "gateway", kind: "signup", url: CLOUD_SIGNUP_URL } as const),
  Object.freeze({ id: "connected-flows", name: "Connected Flows", copy: "flows", kind: "signup", url: CLOUD_SIGNUP_URL } as const),
]);

const GENERAL_LINKS: Readonly<Record<CloudGeneralLinkId, CloudLinkEntry>> = Object.freeze({
  cloud: Object.freeze({ kind: "signup", url: CLOUD_SIGNUP_URL } as const),
  plans: Object.freeze({ kind: "plans", url: CLOUD_PLANS_URL, urlByLanguage: Object.freeze({ es: CLOUD_PLANS_URL_ES }) } as const),
});

/** Every link, by id. Nothing outside this record is a valid destination. */
export const CLOUD_LINKS: Readonly<Record<CloudLinkId, CloudLinkEntry>> = Object.freeze({
  ...GENERAL_LINKS,
  ...Object.fromEntries(CLOUD_FEATURES.map((feature) => [feature.id, feature])),
} as Record<CloudLinkId, CloudLinkEntry>);

/** The product with this id. */
export function cloudFeature(id: CloudFeatureId): CloudFeature {
  const feature = CLOUD_FEATURES.find((item) => item.id === id);
  if (!feature) throw new Error(`unknown Vitral Cloud feature ${JSON.stringify(id)}`);
  return feature;
}
