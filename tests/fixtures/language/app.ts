// `searchIndex` with `language` (tests/search.rs). One table per language; `notes_es` does not declare one.
searchIndex("notes_es", "body");
searchIndex("notes_en", "body", { language: "english" });
searchIndex("notes_pt", "body", { language: "portuguese" });
searchIndex("notes_simple", "body", { language: "simple" });

const LANGUAGE_TABLES = ["notes_es", "notes_en", "notes_pt", "notes_simple"];

function languageTable(table) {
  if (!LANGUAGE_TABLES.includes(table)) throw new Error("unknown table");
  return table;
}

mutation("addNote", {
  access: { public: "fixture: searchIndex language (search.rs)" },
  args: { table: v.string(), tenantId: v.string(), body: v.optional(v.string()) },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    const doc = { id, tenantId: args.tenantId };
    if (args.body !== undefined) doc.body = args.body;
    await ctx.db.insert(languageTable(args.table), doc);
    return id;
  },
});

mutation("setBody", {
  access: { public: "fixture: searchIndex language (search.rs)" },
  args: { table: v.string(), id: v.string(), body: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.patch(languageTable(args.table), args.id, { body: args.body });
    return null;
  },
});

query("searchNotes", {
  access: { public: "fixture: searchIndex language (search.rs)" },
  args: { table: v.string(), tenantId: v.string(), text: v.string() },
  handler: async (ctx, args) =>
    (
      await ctx.db.search(languageTable(args.table), {
        tenantId: args.tenantId,
        field: "body",
        text: args.text,
      })
    ).map((doc) => doc.body),
});
