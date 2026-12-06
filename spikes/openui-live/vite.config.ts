import react from "@vitejs/plugin-react";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";

// The engine repository's own client, not a copy. Keep this in step with `paths` in tsconfig.json.
const engineClient = (file: string) => fileURLToPath(new URL(`../../client/${file}`, import.meta.url));

export default defineConfig({
  plugins: [react()],
  resolve: {
    alias: [
      { find: /^@vitral-dev\/client$/, replacement: engineClient("vitral.ts") },
      { find: /^@vitral-dev\/client\/react$/, replacement: engineClient("react.tsx") },
    ],
    // client/react.tsx imports "react" from a folder with no node_modules: resolve it from here.
    dedupe: ["react", "react-dom"],
  },
  server: {
    // The engine only accepts a browser from an origin in its `allowedOrigins`, and the development
    // identity script allows http://localhost:5173 by default: fail instead of moving to another port.
    host: "127.0.0.1",
    port: 5173,
    strictPort: true,
    // The dev server serves files of this folder only, unless told otherwise.
    fs: { allow: [".", "../../client"] },
    // The page calls /api/generate; the model proxy (server/llm-proxy.mjs) listens on 127.0.0.1 only.
    proxy: {
      "/api/generate": `http://127.0.0.1:${process.env.GENUI_PROXY_PORT ?? "8788"}`,
    },
  },
});
