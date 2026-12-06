import react from "@vitejs/plugin-react";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";

const vendored = (file: string) => fileURLToPath(new URL(`./vendor/vitral-client/${file}`, import.meta.url));

export default defineConfig({
  plugins: [react()],
  resolve: {
    // `@vitral-dev/client` is not on npm yet: use the copy in vendor/vitral-client/. Keep this in
    // step with `paths` in tsconfig.json, and delete both once the package is published.
    alias: [
      { find: /^@vitral-dev\/client$/, replacement: vendored("vitral.ts") },
      { find: /^@vitral-dev\/client\/react$/, replacement: vendored("react.tsx") },
    ],
  },
  // The engine only accepts a browser from an origin in `allowedOrigins`, and the development
  // identity script allows http://localhost:5173 by default: fail instead of moving to another port.
  server: { port: 5173, strictPort: true },
});
