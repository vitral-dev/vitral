import type { MouseEvent, ReactNode } from "react";
import type { ConsoleDefinition, ConsoleModule } from "../../registry";
import { Logo } from "./Logo";
import { navigate } from "./router";
import { ThemeToggle } from "./ThemeToggle";

/**
 * Labels a host can replace without forking the shell. Omitted, they are the
 * self-host defaults below.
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
  editionLabel: "Self-hosted",
  identityLabel: "Operator",
  identityTitle: "Signed in with the admin token",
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
  editionLabel = DEFAULT_SHELL_LABELS.editionLabel,
  identityLabel = DEFAULT_SHELL_LABELS.identityLabel,
  identityTitle = DEFAULT_SHELL_LABELS.identityTitle,
}: ShellProps) {
  return (
    <div className="vc-shell">
      <aside className="vc-sidebar">
        <a className="vc-brand" href="/" onClick={(event) => follow(event, "/")}>
          <Logo />
          <span className="vc-brand-label">Console</span>
        </a>
        <nav aria-label="Console">
          <ul className="vc-nav">
            {definition.nav.map((module) => (
              <li key={module.id}>
                <a
                  className="vc-nav-link"
                  href={module.path}
                  aria-current={active?.id === module.id ? "page" : undefined}
                  onClick={(event) => follow(event, module.path)}
                >
                  {module.title}
                </a>
              </li>
            ))}
          </ul>
        </nav>
        <div className="vc-sidebar-foot">{editionLabel}</div>
      </aside>
      <div className="vc-frame">
        <header className="vc-topbar">
          <div className="vc-topbar-actions">
            <ThemeToggle />
            <span className="vc-operator" title={identityTitle}>
              <span className="vc-operator-dot" aria-hidden="true" />
              {identityLabel}
            </span>
            <button type="button" className="vc-button" onClick={onSignOut}>
              Sign out
            </button>
          </div>
        </header>
        <main className="vc-main">{children}</main>
      </div>
    </div>
  );
}

/** Client-side navigation for a plain left click; anything else keeps the browser default. */
function follow(event: MouseEvent<HTMLAnchorElement>, to: string): void {
  if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  event.preventDefault();
  navigate(to);
}
