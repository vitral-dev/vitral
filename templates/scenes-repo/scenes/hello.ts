// Example scene for a scenes repo. Replace it with your own: the engine loads every *.ts in this
// folder (not subfolders and not imports between files). See CONTRIBUTING.md and the docs.
query("listNotes", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return await ctx.db.query("notes").where({ tenantId: args.tenantId }).take(50).list();
  },
});

mutation("addNote", {
  args: { tenantId: v.string(), text: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("notes", { id, tenantId: args.tenantId, text: args.text, at: ctx.now() });
    return { id };
  },
});
