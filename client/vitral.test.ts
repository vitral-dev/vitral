import { spawn, type ChildProcess } from "node:child_process";
import { createServer } from "node:net";
import { expect, test } from "bun:test";
import { engineStartTimeoutMs, repoRoot, spawnVitral } from "./test/spawn-engine";
import { VitralClient, type Json } from "./vitral";

const pgBase = process.env.VITRAL_TEST_PG ?? "postgres://vitral:vitral@127.0.0.1:54329";
const adminUrl = `${pgBase}/vitral`;

function createKey(dbUrl: string): Promise<string> {
  return new Promise((resolveKey, reject) => {
    const proc = spawnVitral(["keys", "create", "t37"], {
      cwd: repoRoot,
      env: { ...process.env, DATABASE_URL: dbUrl },
      stdio: ["ignore", "pipe", "pipe"],
    });
    let out = "";
    let err = "";
    proc.stdout.on("data", (chunk) => {
      out += String(chunk);
    });
    proc.stderr.on("data", (chunk) => {
      err += String(chunk);
    });
    proc.on("exit", (code) => {
      const key = out.trim().split("\n").find((line) => line.startsWith("vtk_"));
      if (code === 0 && key) resolveKey(key);
      else reject(new Error(err || `keys create exited ${code}`));
    });
  });
}

function titles(result: Json): string[] {
  if (!Array.isArray(result)) return [];
  return result.map((doc) => {
    if (doc && typeof doc === "object" && "title" in doc) {
      return String((doc as { title: Json }).title);
    }
    return "";
  });
}

async function waitFor(
  predicate: () => boolean,
  timeoutMs = 8000,
  describe: () => string = () => "",
): Promise<void> {
  const start = Date.now();
  while (!predicate()) {
    if (Date.now() - start > timeoutMs) {
      // What was visible at the timeout: without it, a flaky CI failure does not say what it was waiting for.
      const state = describe();
      throw new Error(`timed out waiting for a client condition${state ? `: ${state}` : ""}`);
    }
    await Bun.sleep(20);
  }
}

function freePort(): Promise<number> {
  return new Promise((resolvePort, reject) => {
    const server = createServer();
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      if (!address || typeof address === "string") {
        reject(new Error("no free port"));
        return;
      }
      const port = address.port;
      server.close(() => resolvePort(port));
    });
  });
}

function psql(sql: string): Promise<void> {
  return new Promise((resolveDone, reject) => {
    const proc = spawn("psql", [adminUrl, "-v", "ON_ERROR_STOP=1", "-c", sql], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    let err = "";
    proc.stderr.on("data", (chunk) => {
      err += String(chunk);
    });
    proc.on("exit", (code) => {
      if (code === 0) resolveDone();
      else reject(new Error(err || `psql exited ${code}`));
    });
  });
}

function sideSocket(url: string, key: string): Promise<WebSocket> {
  const Socket = OriginalWebSocket;
  const ws = new Socket(url);
  return new Promise((resolveDone, reject) => {
    const fail = () => reject(new Error("side socket did not open"));
    ws.addEventListener(
      "open",
      () => {
        ws.send(JSON.stringify({ type: "authenticate", id: "side-auth", token: key }));
        resolveDone(ws);
      },
      { once: true },
    );
    ws.addEventListener("error", fail, { once: true });
  });
}

function rpc(ws: WebSocket, id: string, message: Json): Promise<Json> {
  return new Promise((resolveDone, reject) => {
    const onMessage = (event: MessageEvent) => {
      const data = JSON.parse(String(event.data)) as {
        id?: string;
        type?: string;
        message?: string;
        result?: Json;
      };
      if (data.id !== id) return;
      ws.removeEventListener("message", onMessage);
      if (data.type === "error") reject(new Error(data.message || "error"));
      else resolveDone((data.result ?? null) as Json);
    };
    ws.addEventListener("message", onMessage);
    ws.send(JSON.stringify(message));
  });
}

const sockets: WebSocket[] = [];
const frames: string[] = [];
const OriginalWebSocket = globalThis.WebSocket;
// host:port of the test server. `sockets` collects every WebSocket in the process (including those
// of clients from other tests that reconnect to dead ports): only this server's sockets count.
let serverHost = "";

function isServerSocket(ws: WebSocket): boolean {
  return serverHost !== "" && new URL(ws.url).host === serverHost;
}

function installTracking(): void {
  function Tracked(this: unknown, url: string | URL, protocols?: string | string[]) {
    const ws =
      protocols === undefined
        ? new OriginalWebSocket(url)
        : new OriginalWebSocket(url, protocols);
    sockets.push(ws);
    ws.addEventListener("message", (event) => {
      const data = (event as MessageEvent).data;
      if (typeof data === "string" && isServerSocket(ws)) frames.push(data);
    });
    return ws;
  }
  Tracked.prototype = OriginalWebSocket.prototype;
  Object.setPrototypeOf(Tracked, OriginalWebSocket);
  globalThis.WebSocket = Tracked as unknown as typeof WebSocket;
}

function currentSocket(): WebSocket {
  const open = sockets.filter((ws) => isServerSocket(ws) && ws.readyState === WebSocket.OPEN);
  const ws = open.at(-1);
  if (!ws) throw new Error("no open socket");
  return ws;
}

function inject(id: string, commit: number, result: Json): void {
  const data = JSON.stringify({ type: "result", id, commit, result });
  currentSocket().dispatchEvent(new MessageEvent("message", { data }));
}

test(
  "the TypeScript client discards a stale commit and resubscribes on reconnect",
  async () => {
    const tenantId = `t37-${crypto.randomUUID()}`;
    const dbName = `vitral_t37_${crypto.randomUUID().replaceAll("-", "")}`;
    const port = await freePort();
    const dbUrl = `${pgBase}/${dbName}`;
    const wsUrl = `ws://127.0.0.1:${port}`;
    let child: ChildProcess | null = null;
    let unsubscribe: (() => void) | null = null;
    let unsubIdem: (() => void) | null = null;
    // Clients of other servers (see the regression below).
    const strangers: (() => void)[] = [];
    const aliens: WebSocket[] = [];
    let tcp: Bun.TCPSocketListener<undefined> | null = null;
    let pester: ReturnType<typeof setInterval> | null = null;
    serverHost = `127.0.0.1:${port}`;
    installTracking();

    const stopServer = async () => {
      if (!child?.pid) return;
      const pid = child.pid;
      try {
        process.kill(-pid, "SIGTERM");
      } catch {
        child.kill("SIGTERM");
      }
      await new Promise<void>((resolveDone) => {
        const timer = setTimeout(() => {
          try {
            process.kill(-pid, "SIGKILL");
          } catch {
            // already exited
          }
          resolveDone();
        }, 3000);
        child?.on("exit", () => {
          clearTimeout(timer);
          resolveDone();
        });
      });
      child = null;
    };

    try {
      await psql(`CREATE DATABASE ${dbName}`);
      child = spawnVitral([], {
        cwd: repoRoot,
        detached: true,
        env: {
          ...process.env,
          DATABASE_URL: dbUrl,
          PORT: String(port),
          SCENES_DIR: "./scenes",
        },
        stdio: ["ignore", "pipe", "pipe"],
      });
      let logs = "";
      child.stdout?.on("data", (chunk) => {
        logs += String(chunk);
      });
      child.stderr?.on("data", (chunk) => {
        logs += String(chunk);
      });
      const started = Date.now();
      while (!logs.includes("vitral on ws://")) {
        if (child.exitCode != null) {
          throw new Error(`the server exited ${child.exitCode}: ${logs}`);
        }
        if (Date.now() - started > engineStartTimeoutMs()) {
          throw new Error(`the server did not start: ${logs}`);
        }
        await Bun.sleep(30);
      }

      // The WebSocket requires a credential: this client runs server-side, so it uses a key.
      const key = await createKey(dbUrl);
      const seen: { result: Json; commit: number }[] = [];
      const client = new VitralClient(wsUrl);
      client.setAuth(() => key);
      unsubscribe = client.subscribe("listTasks", { tenantId }, (result, commit) => {
        seen.push({ result, commit });
      });
      await waitFor(() => seen.length >= 1);
      expect(titles(seen[0].result)).toEqual([]);
      const opened = seen[0].commit;

      const created = (await client.mutation("addTask", {
        tenantId,
        title: "first",
      })) as { id: string };
      expect(typeof created.id).toBe("string");
      await waitFor(() => titles(seen.at(-1)!.result).includes("first"));
      const fresh = seen.at(-1)!;
      expect(fresh.commit).toBeGreaterThan(opened);
      expect(titles(fresh.result)).toContain("first");

      const subId = JSON.parse(frames.find((frame) => frame.includes('"result"')) || "{}").id as string;
      expect(typeof subId).toBe("string");
      const callsBeforeStale = seen.length;
      inject(subId, fresh.commit + 0.5, [{ title: "injected" }]);
      await Bun.sleep(40);
      expect(seen.length).toBe(callsBeforeStale + 1);
      expect(titles(seen.at(-1)!.result)).toEqual(["injected"]);

      const callsAfterInject = seen.length;
      const oldFrame = frames.find((frame) => {
        const message = JSON.parse(frame) as { type?: string; commit?: number };
        return message.type === "result" && message.commit === opened;
      });
      expect(oldFrame).toBeTruthy();
      currentSocket().dispatchEvent(new MessageEvent("message", { data: oldFrame }));
      inject(subId, fresh.commit, [{ title: "stale" }]);
      inject(subId, fresh.commit + 0.5, [{ title: "same" }]);
      await Bun.sleep(50);
      expect(seen.length).toBe(callsAfterInject);
      expect(titles(seen.at(-1)!.result)).toEqual(["injected"]);

      // Regression: in CI this test failed because clients from other files (core/retry) that
      // reconnect forever to dead ports added CLOSED sockets after the real OPEN one, and the
      // wait only looked at the last global socket. Here there are 20 of them during the reconnect.
      for (let index = 0; index < 20; index += 1) {
        const stranger = new VitralClient(`ws://127.0.0.1:1/stranger-${index}`);
        stranger.setAuth(() => "tok");
        strangers.push(stranger.subscribe("listTasks", { tenantId }, () => {}));
      }

      // A TCP listener that accepts and never answers the upgrade: its WebSockets stay CONNECTING and,
      // with the old predicate (last global socket), hide the real OPEN one during the reconnect.
      const hang = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {}, open() {} } });
      tcp = hang;
      const aliensUrl = `ws://127.0.0.1:${hang.port}/stranger`;
      pester = setInterval(() => {
        // Cap: the last global socket stays a foreign one (CONNECTING) without exhausting fds.
        if (aliens.length < 300) aliens.push(new WebSocket(aliensUrl));
      }, 5);

      const live = currentSocket();
      const socketsBefore = sockets.length;
      // Counted before closing: the client can reconnect and receive the snapshot while the
      // mutation below is still in flight (it used to be counted afterwards, and sometimes the
      // snapshot had already arrived, so the wait never finished).
      const seenBeforePhoto = seen.length;
      live.close();
      await waitFor(() => live.readyState === WebSocket.CLOSED);
      const side = await sideSocket(wsUrl, key);
      const added = await rpc(side, "side-add", {
        type: "mutation",
        id: "side-add",
        fn: "addTask",
        args: { tenantId, title: "second" },
      });
      side.close();
      expect(added && typeof added === "object" && "id" in added).toBe(true);

      await waitFor(
        () =>
          sockets.slice(socketsBefore).some((ws) => isServerSocket(ws) && ws.readyState === WebSocket.OPEN),
        8000,
        () =>
          `sockets before=${socketsBefore} now=${sockets.length} all=[${sockets
            .map((ws) => `${isServerSocket(ws) ? "" : "x"}${ws.readyState}`)
            .join(",")}] seen=${seen.length}`,
      );
      clearInterval(pester);
      pester = null;
      for (const ws of aliens) ws.close();
      // The resubscription snapshot can arrive before or after "second": wait until
      // "second" shows up. Everything applied since the close comes from the server (a commit
      // higher than the injected one, without "injected"); a stale frame from the closed socket
      // carries a lower commit and the client discards it.
      await waitFor(
        () => seen.slice(seenBeforePhoto).some((s) => titles(s.result).includes("second")),
        8000,
        () => `since the close: ${JSON.stringify(seen.slice(seenBeforePhoto).map((s) => [s.commit, titles(s.result)]))}`,
      );
      const afterClose = seen.slice(seenBeforePhoto);
      for (const applied of afterClose) {
        expect(applied.commit).toBeGreaterThan(fresh.commit);
        expect(titles(applied.result)).toContain("first");
        expect(titles(applied.result)).not.toContain("injected");
      }
      expect(titles(seen.at(-1)!.result)).toContain("second");

      for (let index = 1; index < seen.length; index += 1) {
        expect(seen[index].commit).toBeGreaterThan(seen[index - 1].commit);
      }

      const active = currentSocket();
      const send = active.send.bind(active);
      active.send = ((data: string | ArrayBufferLike | Blob | ArrayBufferView) => {
        const text = typeof data === "string" ? data : "";
        if (text.includes("no-retry")) {
          active.close();
          return;
        }
        return send(data);
      }) as typeof active.send;
      const callsBeforeCut = seen.length;
      await expect(
        client.mutation("addTask", { tenantId, title: "no-retry" }),
      ).rejects.toThrow("disconnected");
      await Bun.sleep(900);
      expect(seen.length).toBe(callsBeforeCut);

      const check = await sideSocket(wsUrl, key);
      const listed = await rpc(check, "side-list", {
        type: "subscribe",
        id: "side-list",
        fn: "listTasks",
        args: { tenantId },
      });
      check.close();
      const serverTitles = titles(listed);
      expect(serverTitles).toContain("first");
      expect(serverTitles).toContain("second");
      expect(serverTitles).not.toContain("no-retry");
      expect(serverTitles).not.toContain("stale");
      expect(serverTitles).not.toContain("same");

      // The engine announces idempotency. Closing right after the send resends the same key
      // and leaves a single card. Sending the same key by hand comes back with replayed.
      const idemBefore = sockets.length;
      const idem = new VitralClient(wsUrl, { queueWhileDisconnected: true });
      idem.setAuth(() => key);
      const idemSeen: Json[] = [];
      unsubIdem = idem.subscribe("listTasks", { tenantId }, (result) => {
        idemSeen.push(result);
      });
      await waitFor(
        () =>
          idemSeen.length > 0 &&
          sockets.slice(idemBefore).some((ws) => isServerSocket(ws) && ws.readyState === WebSocket.OPEN),
        8000,
        () => `idem sockets=${sockets.length - idemBefore} seen=${idemSeen.length}`,
      );
      const idemSocket = sockets
        .slice(idemBefore)
        .filter((ws) => isServerSocket(ws) && ws.readyState === WebSocket.OPEN)
        .at(-1);
      if (!idemSocket) throw new Error("no socket for the client with a key");
      const idemKey = `unique-${crypto.randomUUID()}`;
      const idemSend = idemSocket.send.bind(idemSocket);
      let closedOnce = false;
      idemSocket.send = ((data: string | ArrayBufferLike | Blob | ArrayBufferView) => {
        const text = typeof data === "string" ? data : "";
        const out = idemSend(data);
        if (!closedOnce && text.includes(idemKey)) {
          closedOnce = true;
          idemSocket.close();
        }
        return out;
      }) as typeof idemSocket.send;
      const addedOnce = await idem.mutation(
        "addTask",
        { tenantId, title: "unique" },
        { idempotencyKey: idemKey },
      );
      expect(addedOnce && typeof addedOnce === "object" && "id" in addedOnce).toBe(true);

      const checkIdem = await sideSocket(wsUrl, key);
      const listedIdem = await rpc(checkIdem, "side-idem", {
        type: "subscribe",
        id: "side-idem",
        fn: "listTasks",
        args: { tenantId },
      });
      const unica = titles(listedIdem).filter((title) => title === "unique");
      expect(unica).toEqual(["unique"]);
      const replayed = await new Promise<Json>((resolveDone, reject) => {
        const onMessage = (event: MessageEvent) => {
          const data = JSON.parse(String(event.data)) as { id?: string; type?: string; message?: string };
          if (data.id !== "side-replay") return;
          checkIdem.removeEventListener("message", onMessage);
          if (data.type === "error") reject(new Error(data.message || "error"));
          else resolveDone(data as Json);
        };
        checkIdem.addEventListener("message", onMessage);
        checkIdem.send(
          JSON.stringify({
            type: "mutation",
            id: "side-replay",
            fn: "addTask",
            args: { tenantId, title: "unique" },
            idempotencyKey: idemKey,
          }),
        );
      });
      checkIdem.close();
      const replay = replayed as { replayed?: boolean; logLines?: unknown; result?: { id?: string } };
      expect(replay.replayed).toBe(true);
      expect(replay.logLines).toEqual([]);
      expect(replay.result?.id).toBe((addedOnce as { id: string }).id);
    } finally {
      unsubscribe?.();
      unsubIdem?.();
      for (const unsub of strangers) unsub();
      if (pester) clearInterval(pester);
      for (const ws of aliens) ws.close();
      tcp?.stop(true);
      for (const ws of sockets) {
        if (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING) {
          ws.close();
        }
      }
      globalThis.WebSocket = OriginalWebSocket;
      serverHost = "";
      await stopServer();
      await psql(`DROP DATABASE IF EXISTS ${dbName} WITH (FORCE)`).catch(() => undefined);
    }
  },
  90_000,
);
