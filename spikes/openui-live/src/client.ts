import { VitralClient } from "@vitral-dev/client";
import { mode, url } from "./config";
import { FakeVitralClient } from "./fixtures/fake-client";
import { createFakeLlm } from "./fixtures/fake-llm";
import { proxyGenerate, type Generate } from "./llm";

function liveClient(): VitralClient {
  const client = new VitralClient(url);
  // The engine runs nothing for a socket that has no credential. For development, a guest token from
  // the engine repository's scripts/dev-identity.ts, which only a local engine accepts. `MODE` is
  // "production" in `vite build` (whatever NODE_ENV says), so this branch and the token are not in a
  // production bundle. A server key (`vtk_...`) or the admin token never goes into code the browser
  // runs, and neither does the model's API key: that stays in the proxy's environment.
  if (import.meta.env.MODE === "development") {
    const token = import.meta.env.VITE_VITRAL_DEV_TOKEN;
    if (token) client.setAuth(() => token);
  }
  return client;
}

/** Fixture mode only: the fake client's data, which the page can pause. */
export const fake = mode === "fixture" ? new FakeVitralClient() : null;

// The fake has the part of VitralClient the page uses (`subscribe` and the auth reads), not the class.
export const client: VitralClient = fake ? (fake as unknown as VitralClient) : liveClient();

export const generate: Generate = mode === "live" ? proxyGenerate : createFakeLlm();
