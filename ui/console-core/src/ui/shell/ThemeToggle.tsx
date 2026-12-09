import { useState } from "react";
import { useConsoleMessages } from "../../i18n/context";
import { applyTheme, currentTheme, type Theme } from "./theme";

export function ThemeToggle() {
  const [theme, setTheme] = useState<Theme>(() => currentTheme());
  const t = useConsoleMessages().shell.theme;
  const next: Theme = theme === "dark" ? "light" : "dark";
  const label = next === "light" ? t.switchToLight : t.switchToDark;
  return (
    <button
      type="button"
      className="vc-button vc-button-ghost"
      aria-label={label}
      title={label}
      onClick={() => {
        applyTheme(next);
        setTheme(next);
      }}
    >
      {theme === "dark" ? t.light : t.dark}
    </button>
  );
}
