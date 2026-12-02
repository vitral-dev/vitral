// The app of the README's worked example (the README quotes this file; a test keeps them equal):
// embed texts with openai:createEmbedding, store each vector in a table with a vectorIndex, and search
// it with the embedding of a question. It binds the OpenAI app's hook:
//
//   openai({ hooks: { onResult: "ai:onResult" } })
//
// The width of the vectors the index expects. text-embedding-3-small returns 1536 numbers when the
// call does not pass `dimensions`; pass `dimensions: 512` there and declare 512 here to shrink both.
const DIMENSION = 1536;

vectorIndex("chunks", "embedding", DIMENSION);

// One row per call to openai:createEmbedding: the texts to embed, then the outcome. Its id is the call's
// `requestId`, the key the hook uses to find its way back.
function startEmbedding(ctx: MutationCtx, tenantId: string, purpose: "index" | "search", texts: string[]): Promise<{ requestId: string }> {
  return (async () => {
    const requestId = ctx.newId();
    await ctx.db.insert("embed_requests", { id: requestId, tenantId, purpose, texts, status: "pending" });
    // The job's idempotency key is the requestId: a second job for the same request still runs, but
    // it replays the first one's stored steps (the OpenAI call and the hook call) while they exist.
    await ctx.scheduler.runAt(ctx.now(), "openai:createEmbedding", { requestId, input: texts }, { idempotencyKey: requestId });
    return { requestId };
  })();
}

// Index up to 64 texts (the most one call takes with this model). Each becomes a `chunks` row,
// searchable, once OpenAI has answered.
mutation("addChunks", {
  args: { tenantId: v.string(), texts: v.array(v.string()) },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    if (args.texts.length < 1 || args.texts.length > 64) throw new Error("send between 1 and 64 texts");
    return startEmbedding(ctx, args.tenantId, "index", args.texts);
  },
});

// Embed a question. The client then subscribes to `searchResults` with the returned requestId.
mutation("startSearch", {
  args: { tenantId: v.string(), question: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return startEmbedding(ctx, args.tenantId, "search", [args.question]);
  },
});

// The hook, bound with `hooks: { onResult: "ai:onResult" }`. Its arguments are exactly what the
// manifest says the app sends; the engine refuses the deploy if these validators do not
// accept them.
internalMutation("ai:onResult", {
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async (ctx, args) => {
    const request = await ctx.db.get("embed_requests", args.requestId);
    // Not a request of this app, or already handled (the action ran this mutation before): nothing to do.
    if (request === null || request.status !== "pending") return null;

    if (!args.ok) {
      // { status, type?, code?, message }: a 4xx that no retry fixes, a missing key, bad arguments.
      await ctx.db.patch("embed_requests", request.id, { status: "failed", error: args.error });
      return null;
    }
    const embeddings = args.result.embeddings as number[][];
    if (embeddings.some((vector) => vector.length !== DIMENSION)) {
      const error = { message: `expected vectors of ${DIMENSION} numbers` };
      await ctx.db.patch("embed_requests", request.id, { status: "failed", error });
      return null;
    }

    if (request.purpose === "search") {
      await ctx.db.patch("embed_requests", request.id, { status: "done", vector: embeddings[0] });
      return null;
    }
    // embeddings[i] is the vector of texts[i].
    const texts = request.texts as string[];
    for (let i = 0; i < texts.length; i++) {
      await ctx.db.insert("chunks", {
        id: ctx.newId(),
        tenantId: request.tenantId,
        requestId: request.id,
        text: texts[i],
        embedding: embeddings[i],
      });
    }
    await ctx.db.patch("embed_requests", request.id, { status: "done" });
    return null;
  },
});

// The five chunks closest to the question, once its embedding has arrived. Reactive: the client
// subscribes with the requestId that `startSearch` returned.
query("searchResults", {
  args: { tenantId: v.string(), requestId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const request = await ctx.db.get("embed_requests", args.requestId, { tenantId: args.tenantId });
    // Not found, or the id of an `addChunks` request: there is no question vector to search with.
    if (request === null || request.purpose !== "search") return null;
    if (request.status !== "done") return { status: request.status, error: request.error ?? null, hits: [] };
    const hits = await ctx.db.vectorSearch("chunks", {
      tenantId: args.tenantId,
      field: "embedding",
      vector: request.vector as number[],
      limit: 5,
    });
    return {
      status: "done",
      error: null,
      hits: hits.map((hit) => ({ id: hit.document.id, text: hit.document.text, distance: hit.distance })),
    };
  },
});
