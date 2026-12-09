import { useConsoleMessages } from "../../i18n/context";

/**
 * The official logo files, chosen by theme in CSS (`.vc-logo` in
 * `styles/console.css`). The SVGs are not redrawn here.
 */
export function Logo({ className = "" }: { className?: string }) {
  const t = useConsoleMessages().shell;
  return <span className={`vc-logo ${className}`.trim()} role="img" aria-label={t.logoLabel} />;
}
