/** Browser entry of the self-host console (bundled by `scripts/build.ts`). */

import "../styles/console.css";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { createOssConsole } from "../oss";
import { CLOUD_UPSELL_META } from "../protocol";
import { ConsoleApp } from "./shell";

// The server sets this from VITRAL_CONSOLE_CLOUD_UPSELL (on unless it is 0).
const upsell = document.querySelector(`meta[name="${CLOUD_UPSELL_META}"]`)?.getAttribute("content") === "on";

const root = document.getElementById("root");
if (root) {
  createRoot(root).render(
    <StrictMode>
      <ConsoleApp console={createOssConsole({ upsell })} upsell={upsell} />
    </StrictMode>,
  );
}
