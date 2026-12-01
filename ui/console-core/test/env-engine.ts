/**
 * A fake engine for the env tests: `/admin/data/tables` for sign-in, and the
 * `/admin/env` routes of `src/admin.rs` over two in-memory maps (container
 * and table). Error texts are the engine's own. Not a test file on its own.
 */

import { ADMIN_TOKEN, engineJson, mockEngine } from "./helpers";

/** An obviously fake value with spaces and a line break, to check it is shown exactly. */
export const SECRET_VALUE = "test-value with  two spaces\nand a second line";

/** An in-memory engine with the `/admin/env` routes of `src/admin.rs`. */
export function envEngine(options: { hang?: boolean } = {}) {
  const container = new Map<string, string>([["REGION", "test-region"]]);
  const table = new Map<string, { value: string; updatedAt: string }>([["API_TOKEN", { value: SECRET_VALUE, updatedAt: "2026-12-01T10:00:00.123456+00:00" }]]);
  const engine = mockEngine(async (request) => {
    if (request.headers.get("authorization") !== `Bearer ${ADMIN_TOKEN}`) {
      return new Response(null, { status: 401, headers: { "www-authenticate": "Bearer" } });
    }
    const url = new URL(request.url);
    if (url.pathname === "/admin/data/tables") return engineJson(200, { tables: [] });
    if (url.pathname === "/admin/env" && request.method === "GET") {
      const names = [...new Set([...container.keys(), ...table.keys()])].sort();
      return engineJson(200, {
        vars: names.map((name) => {
          const row = table.get(name);
          const source = row ? (container.has(name) ? "table (overrides container)" : "table") : "container";
          return { name, source, updatedAt: row?.updatedAt ?? null };
        }),
      });
    }
    const match = /^\/admin\/env\/([^/]+)$/.exec(url.pathname);
    if (!match) return engineJson(404, { error: "no encontrado" });
    if (options.hang) {
      return new Promise<Response>((_, reject) => request.signal.addEventListener("abort", () => reject(request.signal.reason)));
    }
    const name = decodeURIComponent(match[1] ?? "");
    if (!/^[A-Za-z][A-Za-z0-9_]*$/.test(name)) {
      return engineJson(400, { error: `nombre de variable inválido: "${name}" (empieza con letra; solo letras, números y _; hasta 256)` });
    }
    switch (request.method) {
      case "GET": {
        const row = table.get(name);
        const value = row?.value ?? container.get(name);
        if (value === undefined) return engineJson(404, { error: "no existe" });
        const source = row ? (container.has(name) ? "table (overrides container)" : "table") : "container";
        return engineJson(200, { name, value, source }, { "cache-control": "no-store" });
      }
      case "PUT": {
        const body = (await request.json()) as { value?: unknown };
        if (typeof body.value !== "string") return engineJson(400, { error: 'se espera {"value": string}' });
        if (name === "BROKEN_REPLICA") return engineJson(500, { error: "guardado; no se pudo aplicar en esta réplica" });
        table.set(name, { value: body.value, updatedAt: "2026-12-01T11:00:00+00:00" });
        return new Response(null, { status: 204 });
      }
      case "DELETE":
        if (!table.delete(name)) return engineJson(404, { error: "no está en la tabla" });
        return new Response(null, { status: 204 });
    }
    return engineJson(405, { error: "método no permitido" });
  });
  return { ...engine, container, table };
}
