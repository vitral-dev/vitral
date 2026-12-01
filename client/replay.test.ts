// The replay of a `{ custom }` mutation (`REPLAY_CUSTOM`, src/access.rs): the engine does not return the
// stored result. The client treats it as `maybeApplied` and does not resend it. In-memory fake server.
import { afterEach, expect, test } from "bun:test";
import { REPLAY_CUSTOM, VitralClient, VitralMutationError } from "./vitral";

type Msg = { type: string; id: string; fn?: string; args?: any; idempotencyKey?: string };

function fakeServer(answer: string) {
  const mutations: Msg[] = [];
  const server = Bun.serve({
    port: 0,
    fetch(req, srv) {
      if (srv.upgrade(req)) return;
      return new Response("no", { status: 400 });
    },
    websocket: {
      message(ws, raw) {
        const m = JSON.parse(String(raw)) as Msg;
        if (m.type === "authenticate") {
          ws.send(JSON.stringify({ type: "authenticated", id: m.id, identity: null, idempotency: true }));
        } else if (m.type === "subscribe") {
          ws.send(JSON.stringify({ type: "result", id: m.id, commit: 1, result: [] }));
        } else if (m.type === "mutation") {
          mutations.push(m);
          ws.send(JSON.stringify({ type: "error", id: m.id, message: answer }));
        }
      },
    },
  });
  return { url: `ws://127.0.0.1:${server.port}/`, mutations, stop: () => server.stop(true) };
}

const unsubs: (() => void)[] = [];
afterEach(() => {
  for (const unsub of unsubs.splice(0)) unsub();
});

async function ready(c: VitralClient) {
  c.setAuth(() => "tok");
  let first!: () => void;
  const seen = new Promise<void>((resolve) => (first = resolve));
  unsubs.push(c.subscribe("list", {}, () => first()));
  await seen;
}

for (const queue of [false, true]) {
  test(`custom replay: VitralMutationError replay_unavailable, maybeApplied, no resend (queueWhileDisconnected=${queue})`, async () => {
    const s = fakeServer(REPLAY_CUSTOM);
    const c = new VitralClient(s.url, queue ? { queueWhileDisconnected: true } : {});
    await ready(c);
    const err = await c.mutation("add", { n: 1 }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(VitralMutationError);
    const mut = err as VitralMutationError;
    expect(mut.code).toBe("replay_unavailable");
    expect(mut.maybeApplied).toBe(true);
    expect(mut.message).toBe(REPLAY_CUSTOM);
    await Bun.sleep(300);
    expect(s.mutations.length).toBe(1);
    s.stop();
  });

  test(`any other mutation error is still a plain Error (queueWhileDisconnected=${queue})`, async () => {
    const s = fakeServer("no access to this tenant");
    const c = new VitralClient(s.url, queue ? { queueWhileDisconnected: true } : {});
    await ready(c);
    const err = await c.mutation("add", { n: 1 }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(Error);
    expect(err).not.toBeInstanceOf(VitralMutationError);
    expect((err as Error).message).toBe("no access to this tenant");
    s.stop();
  });
}

test("REPLAY_CUSTOM matches the text in src/access.rs", async () => {
  const rust = await Bun.file(new URL("../src/access.rs", import.meta.url)).text();
  expect(rust).toContain(`pub const REPLAY_CUSTOM: &str = "${REPLAY_CUSTOM}";`);
});
