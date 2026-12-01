/** Browser entry of the self-host console (bundled by `scripts/build.ts`). */

import "../styles/console.css";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { createOssConsole } from "../oss";
import { ConsoleApp } from "./shell";

const root = document.getElementById("root");
if (root) {
  createRoot(root).render(
    <StrictMode>
      <ConsoleApp console={createOssConsole()} />
    </StrictMode>,
  );
}
