// Scene for the vector tests of tests/it/external_writes_reconcile.rs (needs the pgvector extension).
index("chunks", "by_tenant_kind", ["tenantId", "kind"]);
vectorIndex("chunks", "embedding", 3);

query("near", {
  access: { public: "fixture: external writes vectors (external_writes_reconcile.rs)" },
  args: { tenantId: v.string(), vector: v.array(v.number()) },
  handler: async (ctx, args) => {
    const hits = await ctx.db.vectorSearch("chunks", {
      tenantId: args.tenantId,
      field: "embedding",
      vector: args.vector,
    });
    return hits.map((hit) => ({ id: hit.document.id, distance: hit.distance }));
  },
});

query("chunksByKind", {
  access: { public: "fixture: external writes vectors (external_writes_reconcile.rs)" },
  args: { tenantId: v.string(), kind: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("chunks")
      .withIndex("by_tenant_kind", (q) => q.eq("tenantId", args.tenantId).eq("kind", args.kind))
      .list();
  },
});
