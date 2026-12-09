import type { MouseEvent, ReactNode } from "react";
import { en } from "../../i18n/en";
import { useConsoleMessages } from "../../i18n/context";
import type { ConsoleDefinition, ConsoleModule } from "../../registry";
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
  /** The page. It renders its own heading; the top bar does not repeat it. */
  children: ReactNode;
}

export function Shell({
  console: definition,
  active,
  onSignOut,
  children,
  editionLabel,
  identityLabel,
  identityTitle,
}: ShellProps) {
  const t = useConsoleMessages().shell;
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
                  {moduleTitle(module, t.moduleTitles)}
                </a>
              </li>
            ))}
          </ul>
        </nav>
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

/** A module's label: the catalog's `shell.moduleTitles[id]`, else the module's own title. */
export function moduleTitle(module: ConsoleModule, titles: Record<string, string>): string {
  const title = Object.prototype.hasOwnProperty.call(titles, module.id) ? titles[module.id] : undefined;
  return title ?? module.title;
}

/** Client-side navigation for a plain left click; anything else keeps the browser default. */
function follow(event: MouseEvent<HTMLAnchorElement>, to: string): void {
  if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  event.preventDefault();
  navigate(to);
}
