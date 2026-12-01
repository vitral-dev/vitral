mutation("reserveAttachment", {
  args: {
    tenantId: v.string(),
    name: v.string(),
    contentType: v.string(),
  },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const reserved = await ctx.storage.reserve({
      tenantId: args.tenantId,
      contentType: args.contentType,
    });
    const id = ctx.newId();
    await ctx.db.insert("attachments", {
      id,
      tenantId: args.tenantId,
      name: args.name,
      fileId: reserved.fileId,
    });
    return { id, fileId: reserved.fileId, token: reserved.token };
  },
});

query("listAttachments", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const docs = await ctx.db
      .query("attachments")
      .where({ tenantId: args.tenantId })
      .list();
    const listed = [];
    for (const doc of docs) {
      const file = await ctx.storage.get(doc.fileId);
      listed.push({
        id: doc.id,
        tenantId: doc.tenantId,
        name: doc.name,
        fileId: doc.fileId,
        file,
      });
    }
    return listed;
  },
});
