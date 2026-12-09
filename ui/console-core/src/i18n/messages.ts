/**
 * The console's message catalog: every piece of text the shell and the
 * pages (except the data browser, which has its own `messages`) show.
 *
 * In a message, `{name}` is a placeholder the console fills in, and text
 * between backticks is shown as code. Keep both when translating.
 */

import type { SignInError } from "../client/session";
import type { DataBrowserKeyScope } from "../client/keys";
import type { METRICS_HISTOGRAM_KEYS } from "../client/metrics";
import type { CloudFeatureCopyKey } from "../upsell/catalog";

type MetricsHistogramKey = (typeof METRICS_HISTOGRAM_KEYS)[number];

/** Every field optional, at every depth. Used for translations that override part of a catalog. */
export type DeepPartial<T> = T extends string ? string : { [K in keyof T]?: DeepPartial<T[K]> };

/** A message whose wording depends on a count: `one` for exactly 1, `other` for any other count. */
export interface PluralMessage {
  one: string;
  other: string;
}

/** Engine error reasons shared by the pages. */
export interface CommonErrorMessages {
  unknown: string;
  network: string;
  unauthorized: string;
  badRequest: string;
  notFound: string;
  conflict: string;
  tooLarge: string;
  unreachable: string;
  malformed: string;
  /** `{status}`: the HTTP status, or `statusUnknown`. */
  engineStatus: string;
  statusUnknown: string;
}

export interface CommonMessages {
  refresh: string;
  loading: string;
  working: string;
  cancel: string;
  dismiss: string;
  revoke: string;
  active: string;
  copied: string;
  errors: CommonErrorMessages;
}

export interface LoginMessages {
  documentTitle: string;
  title: string;
  tokenLabel: string;
  hint: string;
  submit: string;
  submitting: string;
  /** `{min}` */
  tooShort: string;
  errors: Record<SignInError, string>;
}

export interface ShellMessages {
  brand: string;
  navLabel: string;
  logoLabel: string;
  /** Sidebar footer. The `editionLabel` prop wins over it. */
  editionLabel: string;
  /** Badge next to Sign out. The `identityLabel` prop wins over it. */
  identityLabel: string;
  /** Tooltip of that badge. The `identityTitle` prop wins over it. */
  identityTitle: string;
  signOut: string;
  theme: {
    light: string;
    dark: string;
    switchToLight: string;
    switchToDark: string;
  };
  /** `{title}`: the page title. */
  documentTitle: string;
  homeTitle: string;
  noModules: string;
  notFoundTitle: string;
  notFoundText: string;
  /**
   * Navigation and document titles by module id, e.g. `{ logs: "Registros" }`.
   * A module without an entry keeps its own `title`.
   */
  moduleTitles: Record<string, string>;
  login: LoginMessages;
}

export interface LogsMessages {
  title: string;
  intro: string;
  live: string;
  newerLines: string;
  newerLinesTitle: string;
  latest: string;
  status: {
    connecting: string;
    following: string;
    /** `{max}` */
    followingCapped: string;
    stopped: string;
    ended: string;
    failed: string;
    /** `{after}` */
    after: string;
  };
  filters: {
    label: string;
    function: string;
    tenant: string;
    level: string;
    since: string;
    limit: string;
    anyPlaceholder: string;
    anyLevel: string;
    /** `{level}` */
    levelAndAbove: string;
    sincePlaceholder: string;
    limitPlaceholder: string;
    apply: string;
    reset: string;
    invalidLimit: string;
    hint: string;
  };
  columns: {
    time: string;
    level: string;
    function: string;
    kind: string;
    tenant: string;
    call: string;
    result: string;
    message: string;
  };
  noTenant: string;
  /** `{id}` */
  callTitle: string;
  ok: string;
  failed: string;
  empty: {
    following: string;
    /** `{after}` */
    after: string;
    filtered: string;
    none: string;
    /** `{tenant}`. With the `fixedTenant` page option and no other filter. */
    noneTenant: string;
  };
  /** `{tenant}`. Shown above the filters with the `fixedTenant` page option. */
  fixedTenant: string;
  errors: {
    unknown: string;
    badRequest: string;
    stream: string;
    /** `{status}` */
    engine: string;
  };
}

interface KeyFamilyMessages {
  heading: string;
  intro: string;
  formLabel: string;
  namePlaceholder: string;
  create: string;
  issuedRegion: string;
  /** `{name}` */
  issuedTitle: string;
  /** `{name}` */
  secretLabel: string;
  statusLabel: string;
  tableLabel: string;
  loadFailed: string;
  empty: string;
  /** `{name}` in the four below. */
  created: string;
  notCreated: string;
  revoked: string;
  notRevoked: string;
  confirmRevoke: string;
}

export interface KeysMessages {
  title: string;
  intro: string;
  name: string;
  nameRequired: string;
  issuedWarning: string;
  copyKey: string;
  copyFailed: string;
  /** `{time}` */
  revokedAt: string;
  /** `{name}` */
  revokeLabel: string;
  /** `{name}` */
  confirmLabel: string;
  invalidReference: string;
  /** The page intro when the data-browser key section is hidden (`dataBrowserKeys: false`). */
  introApiOnly: string;
  /** `{reason}`. Accessible name of the note on a key row a host made read-only (`reservedNames`). */
  readOnlyLabel: string;
  api: KeyFamilyMessages & {
    tenant: string;
    tenantPlaceholder: string;
    /** `{max}` */
    formHint: string;
    /** `{max}`, `{tenant}`. The form hint with the `fixedTenant` page option. */
    formHintTenant: string;
    /** `{tenant}`. The empty list with the `fixedTenant` page option. */
    emptyTenant: string;
    columns: {
      name: string;
      prefix: string;
      tenant: string;
      created: string;
      lastUsed: string;
      status: string;
      actions: string;
    };
    allTenants: string;
    never: string;
  };
  dataBrowser: KeyFamilyMessages & {
    scope: string;
    chooseScope: string;
    scopeRequired: string;
    scopesLabel: string;
    scopeHints: Record<DataBrowserKeyScope, string>;
    columns: {
      name: string;
      prefix: string;
      scope: string;
      created: string;
      status: string;
      actions: string;
    };
  };
}

export interface EnvMessages {
  title: string;
  intro: string;
  /** Shown under the intro with the `readOnly` page option. */
  readOnly: string;
  formLabel: string;
  name: string;
  value: string;
  namePlaceholder: string;
  save: string;
  clear: string;
  /** `{max}` */
  invalidName: string;
  /** `{bytes}`, `{max}` */
  formHint: string;
  saving: string;
  /** `{name}` in the six below. */
  saved: string;
  savedOverride: string;
  notSaved: string;
  removed: string;
  removedOverride: string;
  notRemoved: string;
  loadFailed: string;
  empty: string;
  /** The empty list with the `readOnly` page option (no form to point to). */
  emptyReadOnly: string;
  columns: {
    name: string;
    source: string;
    updated: string;
    value: string;
    actions: string;
  };
  fromContainer: string;
  /** `{name}` */
  confirmLabel: string;
  confirmRemove: string;
  confirmRemoveOverride: string;
  remove: string;
  edit: string;
  /** `{name}` */
  editLabel: string;
  override: string;
  /** `{name}` */
  overrideLabel: string;
  removeFromTable: string;
  /** `{name}` */
  removeFromTableLabel: string;
  containerOnly: string;
  reveal: string;
  /** `{name}` */
  revealLabel: string;
  hide: string;
  /** `{name}` */
  hideLabel: string;
  emptyString: string;
  /** `{name}`, `{reason}`. Accessible name of the note on a row a host locked (`lockedNames`). */
  lockedLabel: string;
  /** Accessible name of the host's `notice` banner. */
  noticeLabel: string;
  legend: {
    label: string;
    container: string;
    table: string;
    override: string;
  };
}

export interface SqlReadersMessages {
  title: string;
  intro: string;
  /** Shown under the intro with the `readOnly` page option. */
  readOnly: string;
  create: {
    heading: string;
    formLabel: string;
    name: string;
    namePlaceholder: string;
    connections: string;
    tenants: string;
    tenantsPlaceholder: string;
    allowedIps: string;
    allowedIpsPlaceholder: string;
    submit: string;
    /** `{maxName}`, `{maxConnections}`, `{maxIps}` */
    hint: string;
    /** `{maxName}`, `{maxConnections}`, `{maxIps}`, `{tenants}`. The hint with the `fixedTenants` page option. */
    hintFixedTenants: string;
  };
  problems: {
    nameRequired: string;
    /** `{name}` */
    nameReserved: string;
    /** `{max}` */
    nameInvalid: string;
    /** `{max}` */
    connections: string;
    /** `{max}` */
    tooManyIps: string;
  };
  list: {
    heading: string;
    hint: string;
    statusLabel: string;
    tableLabel: string;
    loadFailed: string;
    empty: string;
    /** The empty list with the `readOnly` page option (no create form to point to). */
    emptyReadOnly: string;
    columns: {
      role: string;
      tenants: string;
      allowedIps: string;
      created: string;
      status: string;
      actions: string;
    };
  };
  allTenants: string;
  none: string;
  /** `{role}` (`{name}` for `notCreated`) in the seven below. */
  created: string;
  notCreated: string;
  ipsSaved: string;
  ipsCleared: string;
  ipsNotSaved: string;
  revoked: string;
  notRevoked: string;
  hardening: {
    label: string;
    /** `{status}` */
    title: string;
    body: string;
    stillMissing: string;
    missingLabel: string;
  };
  issued: {
    region: string;
    /** `{role}` */
    title: string;
    warning: string;
    detailsLabel: string;
    user: string;
    database: string;
    schema: string;
    password: string;
    /** `{role}` */
    passwordLabel: string;
    tenants: string;
    allowedIps: string;
    connections: string;
    hostHint: string;
    skipped: string;
    skippedLabel: string;
    copyPassword: string;
    copyFailed: string;
  };
  ipEditor: {
    /** `{role}` */
    label: string;
    field: string;
    hint: string;
    save: string;
    edit: string;
    /** `{role}` */
    editLabel: string;
  };
  /** `{role}` */
  revokeLabel: string;
  /** `{role}` */
  confirmLabel: string;
  confirmRevoke: string;
  status: {
    roleMissing: string;
    roleMissingTitle: string;
    loginDisabled: string;
    loginDisabledTitle: string;
  };
  invalidReference: string;
}

export interface MetricsMessages {
  title: string;
  intro: string;
  /** `{seconds}` */
  autoRefresh: string;
  /** `{time}` */
  updatedAt: string;
  notReported: string;
  none: string;
  /** `{tenant}`. Shown under the intro with the `tenant` page option. */
  tenantScope: string;
  /** Label of a section whose figures cover every tenant, with the `tenant` page option. */
  engineWide: string;
  jobs: {
    title: string;
    missing: string;
    failed: string;
    pending: string;
    due: string;
    running: string;
    oldestDue: string;
  };
  pressure: {
    title: string;
    missing: string;
    cpu: string;
    waiting: string;
    processCpu: string;
    byArea: string;
    area: string;
    cpuTime: string;
    count: string;
  };
  alerts: {
    title: string;
    missing: string;
    off: string;
    noneFiring: string;
    /** `{tenant}` */
    noneFiringTenant: string;
    firingLabel: string;
    rule: string;
    tenant: string;
    value: string;
    firingFor: string;
    deployment: string;
    deliveryLabel: string;
    notifiers: string;
    interval: string;
    lastEval: string;
    notYet: string;
    sent: string;
    sendErrors: string;
    lastErrorLabel: string;
    lastError: string;
  };
  latency: {
    title: string;
    hint: string;
    showEmpty: string;
    /** `{count}` */
    hidden: PluralMessage;
    missing: string;
    noSamples: string;
    /** `{count}` */
    more: string;
    moreLabel: string;
    measure: string;
    path: string;
    count: string;
    max: string;
    allPaths: string;
    histograms: Record<MetricsHistogramKey, string>;
  };
  tenants: {
    title: string;
    hint: string;
    missing: string;
    /** `{count}` */
    tracked: string;
    noCalls: string;
    /** `{tenant}`. The hint with the `tenant` page option. */
    hintTenant: string;
    /** `{tenant}`. The tenant is not among the tenants the engine reports. */
    tenantNotReported: string;
    tableLabel: string;
    tenant: string;
    calls: string;
    errors: string;
    busyTime: string;
    queries: string;
    mutations: string;
    subscribes: string;
    http: string;
    subscriptions: string;
    connections: string;
    limited: string;
  };
  limits: {
    title: string;
    hint: string;
    missing: string;
    enforced: string;
    yes: string;
    no: string;
    overrides: string;
    defaults: string;
  };
  counters: {
    title: string;
    missing: string;
    showZero: string;
    /** `{count}` */
    hidden: PluralMessage;
    allZero: string;
    counter: string;
    value: string;
  };
  /** Units around an already formatted number. */
  units: {
    milliseconds: string;
    seconds: string;
    minutesSeconds: string;
    hoursMinutes: string;
    daysHours: string;
    percent: string;
  };
  staleData: string;
  setup: string;
  errors: {
    notConfigured: string;
    disabled: string;
    tokenRejected: string;
  };
}

/**
 * The "Vitral Cloud" section and the sidebar links to it, shown only when
 * the host turns them on. Product names come from `src/upsell/catalog.ts`
 * and are not translated; `{name}` below is one of them.
 */
export interface UpsellMessages {
  /** Navigation label and page heading. */
  title: string;
  intro: string;
  /** Badge on each product card. */
  available: string;
  /** Primary call to action (sign-up page). */
  tryCloud: string;
  /** Secondary link (plans page). */
  seePlans: string;
  /** Card link to a product's documentation. */
  docs: string;
  /** Accessible name of a card's docs link. `{name}` */
  docsLabel: string;
  /** Accessible name of a card's sign-up link. `{name}` */
  tryCloudLabel: string;
  /** Appended to the accessible name of every outbound link. */
  newTab: string;
  /** Accessible name of the sidebar links group. */
  sidebarLabel: string;
  /** Accessible name of the product list. */
  listLabel: string;
  /** One generic line per product, by its catalog `copy` key. */
  features: Record<CloudFeatureCopyKey, string>;
}

export interface ConsoleMessages {
  common: CommonMessages;
  shell: ShellMessages;
  logs: LogsMessages;
  keys: KeysMessages;
  env: EnvMessages;
  sqlReaders: SqlReadersMessages;
  metrics: MetricsMessages;
  upsell: UpsellMessages;
}
