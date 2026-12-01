import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";
import { ERROR_CODES, FILTER_OPS } from "../src/core/index";
import { FILTER_OP_KEY, hasMessage, t, type Messages } from "../src/core/i18n";

const en = JSON.parse(readFileSync(join(import.meta.dir, "../messages/en.json"), "utf8")) as Messages;
const es = JSON.parse(readFileSync(join(import.meta.dir, "../messages/es.json"), "utf8")) as Messages;

function flatten(messages: Messages, prefix = ""): string[] {
  const keys: string[] = [];
  for (const [key, value] of Object.entries(messages)) {
    const path = prefix ? `${prefix}.${key}` : key;
    if (typeof value === "string") keys.push(path);
    else keys.push(...flatten(value, path));
  }
  return keys.sort();
}

function placeholders(text: string): string[] {
  return [...text.matchAll(/\{([A-Za-z0-9_]+)\}/g)].map((match) => match[1] ?? "").sort();
}

const PLAN: Record<string, [string, string]> = {
  "nav.data": ["Data", "Datos"],
  title: ["Data browser", "Explorador de datos"],
  readOnlyBadge: ["Read-only", "Solo lectura"],
  "loading.label": ["Loading", "Cargando"],
  "loading.rows": ["Loading rows", "Cargando filas"],
  "tables.search": ["Search tables", "Busca una tabla"],
  "tables.undeclared": ["Without schema", "Sin esquema"],
  "tables.allDocuments": ["All documents", "Todos los documentos"],
  "rows.estimate": ["≈ {count} rows", "≈ {count} filas"],
  "rows.countExact": ["Count exactly", "Contar exacto"],
  "rows.countCapped": ["More than {count} rows", "Más de {count} filas"],
  "filter.add": ["Add filter", "Agregar filtro"],
  "filter.clear": ["Clear filters", "Quitar filtros"],
  "filter.tenant": ["Tenant", "Tenant"],
  "filter.ops.contains": ["contains", "contiene"],
  "filter.ops.startsWith": ["starts with", "empieza con"],
  "filter.ops.isNull": ["is empty", "está vacío"],
  "sort.label": ["Sort by {column}", "Ordenar por {column}"],
  "sort.scanWarning": ["This sort reads the whole table and may be slow.", "Este orden lee toda la tabla y puede tardar."],
  "empty.table": ["This table has no rows yet.", "Esta tabla todavía no tiene filas."],
  "empty.filtered": ["No rows match these filters.", "Ninguna fila coincide con estos filtros."],
  "empty.noDeployment": ["You don't have a running deployment yet.", "Todavía no tienes un deployment en marcha."],
  "empty.noTables": ["Define a table with defineTable to see it here.", "Define una tabla con defineTable para verla aquí."],
  "empty.newDocument": ["New document", "Nuevo documento"],
  "cell.truncated": ["Truncated · {size}", "Recortado · {size}"],
  "cell.loadFull": ["Load full value", "Cargar valor completo"],
  "cell.masked": ["Hidden value", "Valor oculto"],
  "cell.maskedEmail": ["Masked email", "Correo enmascarado"],
  "cell.reveal": ["Reveal", "Mostrar"],
  "cell.revealColumn": ["Reveal {column}", "Mostrar {column}"],
  "drawer.copyJson": ["Copy as JSON", "Copiar como JSON"],
  "drawer.copyId": ["Copy ID", "Copiar ID"],
  "limit.reached": [
    "Showing the first {count} rows. Add a filter to narrow it down.",
    "Se muestran las primeras {count} filas. Agrega un filtro para acotar.",
  ],
  "error.timeout": [
    "The query took too long. Sort by ID or filter by tenant to make it faster.",
    "La consulta tardó demasiado. Ordena por ID o filtra por tenant para que sea más rápida.",
  ],
  "error.busy": ["The deployment is busy. Retrying…", "El deployment está ocupado. Reintentando…"],
  "error.busyAuto": [
    "The deployment is busy. Retrying automatically in {seconds} seconds.",
    "El deployment está ocupado. Reintentando automáticamente en {seconds} segundos.",
  ],
  "error.engineOutdated": [
    "This deployment needs an update to use the data browser.",
    "Este deployment necesita una actualización para usar el explorador de datos.",
  ],
  "error.forbidden": ["You don't have access to this deployment's data.", "No tienes acceso a los datos de este deployment."],
  "error.generic": ["Something went wrong. Try again.", "Algo salió mal. Inténtalo de nuevo."],
  "action.retry": ["Retry", "Reintentar"],
  "action.refresh": ["Refresh", "Actualizar"],
  "action.sortById": ["Sort by ID", "Ordenar por ID"],
  "action.narrowByTenant": ["Narrow by tenant", "Acotar por tenant"],
  "mode.readOnly": ["Read-only", "Solo lectura"],
  "mode.engineNoWrites": [
    "This deployment needs an update before you can edit. You can still view data.",
    "Este deployment necesita una actualización para poder editar. Todavía puedes ver los datos.",
  ],
  "mode.editingOff": ["Editing is off for this deployment.", "La edición está apagada en este deployment."],
  "mode.editingOffSettings": ["Turn on data editing in settings.", "Enciende la edición de datos en los ajustes."],
  "mode.userCannotWrite": ["You can't edit data in this deployment.", "No puedes editar los datos de este deployment."],
  "table.protected": ["Protected", "Protegida"],
  "table.protectedReason": [
    "This table is locked. You can view it, not change it.",
    "Esta tabla está bloqueada. Puedes verla, no cambiarla.",
  ],
  "table.hidden": ["This table is not available.", "Esta tabla no está disponible."],
  "table.undeclared": [
    "You can delete documents in this table, not edit or add them.",
    "Puedes borrar documentos en esta tabla, no editarlos ni agregarlos.",
  ],
  "copy.copied": ["Copied", "Copiado"],
  "export.csv": ["Export CSV", "Exportar CSV"],
  "export.truncated": ["Export stopped at {count} rows.", "La exportación se detuvo en {count} filas."],
  "oss.login.title": ["Sign in to your Vitral dashboard", "Entra a tu dashboard de Vitral"],
  "oss.login.token": ["Admin token", "Token de administración"],
  "oss.login.hint": [
    "Use the value of VITRAL_ADMIN_TOKEN. It is never stored in the browser.",
    "Usa el valor de VITRAL_ADMIN_TOKEN. Nunca se guarda en el navegador.",
  ],
};

test("English and Spanish have the same keys and the same placeholders", () => {
  const keys = flatten(en);
  expect(flatten(es)).toEqual(keys);
  for (const key of keys) {
    expect(hasMessage(en, key)).toBe(true);
    expect(placeholders(t(en, key))).toEqual(placeholders(t(es, key)));
    expect(t(es, key)).not.toMatch(/\busted(?:es)?\b/i);
  }
});

test("plan copy and every error code have a message", () => {
  for (const [key, [english, spanish]] of Object.entries(PLAN)) {
    expect(t(en, key)).toBe(english);
    expect(t(es, key)).toBe(spanish);
  }
  for (const code of ERROR_CODES) {
    expect(hasMessage(en, `error.${code}`)).toBe(true);
    expect(hasMessage(es, `error.${code}`)).toBe(true);
  }
  expect(hasMessage(en, "error.internal")).toBe(true);
  expect(t(en, "error.query_timeout")).toBe(t(en, "error.timeout"));
  expect(t(es, "error.query_timeout")).toBe(t(es, "error.timeout"));
  expect(t(en, "error.internal")).toBe(t(en, "error.generic"));
  for (const op of FILTER_OPS) {
    expect(hasMessage(en, FILTER_OP_KEY[op])).toBe(true);
    expect(hasMessage(es, FILTER_OP_KEY[op])).toBe(true);
  }
  const blob = JSON.stringify(en) + JSON.stringify(es);
  expect(blob).not.toMatch(/ChatConnector|WAstarter/);
});

test("interpolation replaces {name} and falls back to the key", () => {
  expect(t(en, "rows.estimate", { count: 12 })).toBe("≈ 12 rows");
  expect(t(es, "rows.estimate", { count: 12 })).toBe("≈ 12 filas");
  expect(t(en, "sort.label", { column: "amount" })).toBe("Sort by amount");
  expect(t(en, "rows.estimate", {})).toBe("≈ {count} rows");
  expect(t(en, "no.such")).toBe("no.such");
  expect(t({ a: "x{name}y" }, "a", { name: "$&" })).toBe("x$&y");
  expect(t(en, "error")).toBe("error");
});
