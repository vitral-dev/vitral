// The real server for the `client/auth` integration tests: its own database via psql and the
// prebuilt engine, like `client/vitral.test.ts`. Not a test file.
import { spawn, type ChildProcess } from "node:child_process";
import { createServer } from "node:net";
import { engineStartTimeoutMs, repoRoot, spawnVitral } from "../../test/spawn-engine";

const pgBase = process.env.VITRAL_TEST_PG ?? "postgres://vitral:vitral@127.0.0.1:54329";
export const adminUrl = `${pgBase}/vitral`;
// The test constant from `tests/auth_password.rs`. Not a secret.
export const TEST_MASTER_KEY = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

export function freePort(): Promise<number> {
  return new Promise((resolvePort, reject) => {
    const server = createServer();
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      if (!address || typeof address === "string") {
        reject(new Error("no free port"));
        return;
      }
      const p = address.port;
      server.close(() => resolvePort(p));
    });
  });
}

export function psql(url: string, args: string[]): Promise<string> {
  return new Promise((resolveDone, reject) => {
    const proc = spawn("psql", [url, "-v", "ON_ERROR_STOP=1", ...args], { stdio: ["ignore", "pipe", "pipe"] });
    let out = "";
    let err = "";
    proc.stdout.on("data", (chunk) => {
      out += String(chunk);
    });
    proc.stderr.on("data", (chunk) => {
      err += String(chunk);
    });
    proc.on("exit", (code) => {
      if (code === 0) resolveDone(out);
      else reject(new Error(err || `psql exited ${code}`));
    });
  });
}

export interface TestServer {
  port: number;
  httpUrl: string;
  wsUrl: string;
  dbUrl: string;
  /** The verification code, like `tests/auth_password.rs`: taken from the `sendEmail` job. Never printed. */
  verificationCode(email: string): Promise<string>;
  /** Stops the server and drops the database. */
  stop(): Promise<void>;
}

/**
 * Creates a `<dbPrefix><uuid>` database, starts the engine with the scenes in
 * `client/auth/test/scenes`, and waits for `vitral on ws://`. `env` is added to the process environment.
 */
export async function startServer(o: { dbPrefix: string; env?: Record<string, string> }): Promise<TestServer> {
  const dbName = `${o.dbPrefix}${crypto.randomUUID().replaceAll("-", "")}`;
  const dbUrl = `${pgBase}/${dbName}`;
  const port = await freePort();
  const httpUrl = `http://127.0.0.1:${port}`;
  const wsUrl = `ws://127.0.0.1:${port}`;
  await psql(adminUrl, ["-c", `CREATE DATABASE ${dbName}`]);
  let child: ChildProcess | null = spawnVitral([], {
    cwd: repoRoot,
    detached: true,
    env: {
      ...process.env,
      DATABASE_URL: dbUrl,
      PORT: String(port),
      SCENES_DIR: "client/auth/test/scenes",
      VITRAL_ACCESS: "enforce",
      VITRAL_MASTER_KEY: TEST_MASTER_KEY,
      ...(o.env ?? {}),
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

  async function stopServer(): Promise<void> {
    if (!child?.pid) return;
    const proc = child;
    const pid = proc.pid!;
    try {
      process.kill(-pid, "SIGTERM");
    } catch {
      proc.kill("SIGTERM");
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
      proc.on("exit", () => {
        clearTimeout(timer);
        resolveDone();
      });
    });
    child = null;
  }

  const started = Date.now();
  try {
    while (!logs.includes("vitral on ws://")) {
      if (child.exitCode != null) throw new Error(`the server exited ${child.exitCode}: ${logs}`);
      if (Date.now() - started > engineStartTimeoutMs()) throw new Error(`the server did not start: ${logs}`);
      await Bun.sleep(30);
    }
  } catch (error) {
    // Like the afterAll would: leave neither the process nor the database behind.
    await stopServer();
    await psql(adminUrl, ["-c", `DROP DATABASE IF EXISTS ${dbName} WITH (FORCE)`]).catch(() => undefined);
    throw error;
  }

  return {
    port,
    httpUrl,
    wsUrl,
    dbUrl,
    async verificationCode(email: string): Promise<string> {
      const sql =
        "SELECT args->>'code' FROM jobs WHERE name = 'email:sendAuthEmail' AND args->>'template' = 'verify_email' " +
        `AND args->>'email' = '${email.replaceAll("'", "''")}' ORDER BY run_at DESC LIMIT 1`;
      const out = (await psql(dbUrl, ["-tAc", sql])).trim();
      if (!/^\d{8}$/.test(out)) throw new Error("no verification code in jobs");
      return out;
    },
    async stop() {
      await stopServer();
      await psql(adminUrl, ["-c", `DROP DATABASE IF EXISTS ${dbName} WITH (FORCE)`]).catch(() => undefined);
    },
  };
}
