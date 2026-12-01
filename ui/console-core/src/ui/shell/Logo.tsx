/**
 * The official logo files, chosen by theme in CSS (`.vc-logo` in
 * `styles/console.css`). The SVGs are not redrawn here.
 */
export function Logo({ className = "" }: { className?: string }) {
  return <span className={`vc-logo ${className}`.trim()} role="img" aria-label="Vitral" />;
}
