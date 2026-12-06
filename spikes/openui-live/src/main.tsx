import "./no-devtools";
import { VitralProvider } from "@vitral-dev/client/react";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import { client } from "./client";
import "./styles.css";

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <VitralProvider client={client}>
      <App />
    </VitralProvider>
  </StrictMode>,
);
