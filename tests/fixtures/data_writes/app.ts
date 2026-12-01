defineTable("deals", {
  title: v.string(),
  note: v.optional(v.string()),
  status: v.union(v.literal("open"), v.literal("lost")),
});
index("deals", "by_status", ["status"]);
searchIndex("deals", "title");

defineTable("chunks", {
  title: v.string(),
  embedding: v.array(v.number()),
});
vectorIndex("chunks", "embedding", 3);

query("listDeals", {
  args: { status: v.string() },
  access: { public: "fixture: a browser write wakes the list" },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("deals")
      .withIndex("by_status", (q) => q.eq("status", args.status))
      .collect();
  },
});

defineTable("team", {
  uid: v.string(),
  role: v.optional(v.string()),
});

defineTable("roles", {
  uid: v.string(),
  role: v.string(),
});

query("whoIsOnTheTeam", {
  args: { tenantId: v.string() },
  access: { member: { table: "team", userField: "uid", role: ["admin"] } },
  handler: async () => [],
});

query("whoHasTheRole", {
  args: { tenantId: v.string() },
  access: { member: { table: "roles", userField: "uid", role: ["admin"] } },
  handler: async () => [],
});

// `protected: true`: the Data Browser does not write to it. A second declaration without the option does not reopen it.
defineTable("ledger", { note: v.string() }, { protected: true });
defineTable("ledger", { note: v.string() });
