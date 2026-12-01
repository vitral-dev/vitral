// `filterFields`: the engine copies `kind` into the index row so `vectorSearch` can filter on it
// before applying the `limit`.
vectorIndex("notes", "embedding", 3, { filterFields: ["kind"] });

mutation("addNote", {
  args: {
    tenantId: v.string(),
    text: v.string(),
    embedding: v.array(v.number()),
    kind: v.optional(v.string()),
  },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const id = ctx.newId();
    const doc = {
      id,
      tenantId: args.tenantId,
      text: args.text,
      embedding: args.embedding,
    };
    if (args.kind !== undefined) doc.kind = args.kind;
    await ctx.db.insert("notes", doc);
    return { id };
  },
});

query("nearestNotes", {
  args: {
    tenantId: v.string(),
    vector: v.array(v.number()),
    limit: v.optional(v.number()),
    // A list means OR: `["faq", "doc"]`.
    kinds: v.optional(v.array(v.string())),
  },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return await ctx.db.vectorSearch("notes", {
      tenantId: args.tenantId,
      field: "embedding",
      vector: args.vector,
      limit: args.limit,
      filter: args.kinds === undefined ? undefined : { kind: args.kinds },
    });
  },
});
