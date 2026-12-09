/**
 * Self-host entry: `bun src/host/main.ts`.
 *
 * Serves the built UI from `dist/` (run `bun run build` first) and the
 * console API. Configuration is in `src/server/config.ts`.
 */

import { existsSync } from "node:fs";
import { join } from "node:path";
import { ConsoleConfigError, createConsoleServer, readConsoleConfig } from "../server";
import { contentTypeFor, type AssetSource } from "../server/page";

const DIST = join(import.meta.dir, "../../dist");

function fileAssets(root: string): AssetSource {
  async function serve(path: string, cache: string): Promise<Response | null> {
    const file = Bun.file(path);
    if (!(await file.exists())) return null;
    const type = contentTypeFor(path) ?? "application/octet-stream";
    return new Response(file, { headers: { "content-type": type, "cache-control": cache } });
  }
  return {
    // Entry files keep a stable name; hashed files can be cached for good.
    asset: (name) => serve(join(root, "assets", name), /-[a-z0-9]{8,}\./i.test(name) ? "public, max-age=31536000, immutable" : "no-cache"),
    favicon: () => serve(join(root, "favicon.svg"), "public, max-age=86400"),
  };
}

function main(): void {
  let config;
  try {
    config = readConsoleConfig(process.env);
  } catch (error) {
    if (error instanceof ConsoleConfigError) {
      console.error(`console: ${error.message}`);
      process.exit(1);
    }
    throw error;
  }
  for (const warning of config.warnings) console.warn(`console: warning: ${warning}`);
  if (!existsSync(join(DIST, "assets", "main.js"))) {
    console.warn("console: warning: dist/ is missing. Run `bun run build` so the page has its script and styles.");
  }

  const app = createConsoleServer({
    engineUrl: config.engineUrl,
    sessionSecret: config.sessionSecret,
    secureCookies: config.secureCookies,
    sessionTtlSeconds: config.sessionTtlSeconds,
    trustedProxies: config.trustedProxies,
    // Sent only to the engine's GET /metrics; never logged or sent to the browser.
    metricsToken: config.metricsToken,
    // Links out to Vitral Cloud; on unless VITRAL_CONSOLE_CLOUD_UPSELL=0. The console sends nothing for it.
    upsell: config.upsell,
    assets: fileAssets(DIST),
  });

  const server = Bun.serve({
    hostname: config.host,
    port: config.port,
    fetch(request, bunServer) {
      // The TCP peer. A forwarded header counts only through CONSOLE_TRUSTED_PROXIES (see client-address.ts).
      const address = bunServer.requestIP(request)?.address;
      return app.fetch(request, {
        clientAddress: address,
        // A log follow can be quiet for longer than Bun's idle timeout (10 s): lift it for that request only.
        onStream: () => bunServer.timeout(request, 0),
      });
    },
  });
  console.log(`console: listening on http://${server.hostname}:${server.port} (engine ${app.engine.baseUrl})`);
  if (config.metricsToken === null) console.log("console: the Metrics screen is off (no usable VITRAL_METRICS_TOKEN on the console)");

  // As PID 1 in a container nothing stops the process on SIGTERM unless it does so itself.
  for (const signal of ["SIGTERM", "SIGINT"] as const) {
    process.on(signal, () => {
      void server.stop(true).finally(() => process.exit(0));
    });
  }
}

main();
