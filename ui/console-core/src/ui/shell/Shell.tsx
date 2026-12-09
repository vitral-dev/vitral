import type { MouseEvent, ReactNode } from "react";
import { en } from "../../i18n/en";
import { useConsoleMessages } from "../../i18n/context";
import type { ConsoleMessages } from "../../i18n/messages";
import type { ConsoleDefinition, ConsoleModule } from "../../registry";
import { CloudSidebarCta } from "../upsell/CloudSidebarCta";
import { CLOUD_UPSELL_MODULE_ID } from "../upsell/CloudUpsellPage";
import { Logo } from "./Logo";
import { navigate } from "./router";
import { ThemeToggle } from "./ThemeToggle";

/**
 * Labels a host can replace without forking the shell. Omitted, they come
 * from the message catalog (`shell.editionLabel`, …), whose English defaults
 * are the self-host labels below.
 */
export interface ShellLabels {
  /** Sidebar footer. Default: "Self-hosted". */
  editionLabel?: ReactNode;
  /** Badge next to Sign out. Default: "Operator". */
  identityLabel?: ReactNode;
  /** Tooltip of that badge. Default: "Signed in with the admin token". */
  identityTitle?: string;
}

export const DEFAULT_SHELL_LABELS = {
  editionLabel: en.shell.editionLabel,
  identityLabel: en.shell.identityLabel,
  identityTitle: en.shell.identityTitle,
} as const satisfies Required<ShellLabels>;

export interface ShellProps extends ShellLabels {
  console: ConsoleDefinition;
  active: ConsoleModule | null;
  onSignOut: () => void;
  /**
   * Show the "Try Vitral Cloud" and "See plans" links in the sidebar footer.
   * Default `false`: only the self-host console turns it on (see
   * `VITRAL_CONSOLE_CLOUD_UPSELL`), so a host that embeds the shell never
   * shows them unless it asks to.
   */
  upsell?: boolean;
  /** The page. It renders its own heading; the top bar does not repeat it. */
  children: ReactNode;
}

export function Shell({
  console: definition,
  active,
  onSignOut,
  children,
  upsell = false,
  editionLabel,
  identityLabel,
  identityTitle,
}: ShellProps) {
  const messages = useConsoleMessages();
  const t = messages.shell;
  return (
    <div className="vc-shell">
      <aside className="vc-sidebar">
        <a className="vc-brand" href="/" onClick={(event) => follow(event, "/")}>
          <Logo />
          <span className="vc-brand-label">{t.brand}</span>
        </a>
        <nav aria-label={t.navLabel}>
          <ul className="vc-nav">
            {definition.nav.map((module) => (
              <li key={module.id}>
                <a
                  className="vc-nav-link"
                  href={module.path}
                  aria-current={active?.id === module.id ? "page" : undefined}
                  onClick={(event) => follow(event, module.path)}
                >
                  {moduleTitle(module, messages)}
                </a>
              </li>
            ))}
          </ul>
        </nav>
        {upsell && <CloudSidebarCta />}
        <div className="vc-sidebar-foot">{editionLabel === undefined ? t.editionLabel : editionLabel}</div>
      </aside>
      <div className="vc-frame">
        <header className="vc-topbar">
          <div className="vc-topbar-actions">
            <ThemeToggle />
            <span className="vc-operator" title={identityTitle === undefined ? t.identityTitle : identityTitle}>
              <span className="vc-operator-dot" aria-hidden="true" />
              {identityLabel === undefined ? t.identityLabel : identityLabel}
            </span>
            <button type="button" className="vc-button" onClick={onSignOut}>
              {t.signOut}
            </button>
          </div>
        </header>
        <main className="vc-main">{children}</main>
      </div>
    </div>
  );
}

/** Catalog section of each built-in page whose `title` names its module. */
const SECTION_BY_MODULE_ID = {
  logs: "logs",
  keys: "keys",
  env: "env",
  "sql-readers": "sqlReaders",
  metrics: "metrics",
  [CLOUD_UPSELL_MODULE_ID]: "upsell",
} as const satisfies Record<string, keyof ConsoleMessages>;

/**
 * A module's label in the navigation and the document title. First match wins:
 *
 * 1. `shell.moduleTitles[id]` in the catalog;
 * 2. the module's own `title`, when it is not the built-in English one (a
 *    page's `messages.title` option, or a host's own module);
 * 3. for a built-in page, its catalog section's `title` (`logs.title`, …);
 * 4. the module's own `title`.
 */
export function moduleTitle(module: ConsoleModule, messages: ConsoleMessages): string {
  const titles = messages.shell.moduleTitles;
  if (Object.prototype.hasOwnProperty.call(titles, module.id) && typeof titles[module.id] === "string") return titles[module.id]!;
  if (!Object.prototype.hasOwnProperty.call(SECTION_BY_MODULE_ID, module.id)) return module.title;
  const section = SECTION_BY_MODULE_ID[module.id as keyof typeof SECTION_BY_MODULE_ID];
  return module.title === en[section].title ? messages[section].title : module.title;
}

/** Client-side navigation for a plain left click; anything else keeps the browser default. */
function follow(event: MouseEvent<HTMLAnchorElement>, to: string): void {
  if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  event.preventDefault();
  navigate(to);
}
