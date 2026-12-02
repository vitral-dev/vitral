// openai:createEmbedding: vectors for up to 64 texts (POST /v1/embeddings), ready for a vectorIndex.
import { decodeFloat32 } from "../lib/base64";
import { missingKey, post, readKey } from "../lib/http";
import { finish } from "../lib/report";
import { type Outcome, type Usage, countOf, failure, invalid, isRecord } from "../lib/result";

const OPERATION = "openai:createEmbedding";
const EMBEDDINGS_PATH = "/v1/embeddings";
const DEFAULT_MODEL = "text-embedding-3-small";

// The size budget (the README explains it). The engine caps a fetch response at 1 MiB and a 2xx
// over the cap fails the fetch, so a batch is limited by the number of floats it may return, not
// only by the number of inputs. The vectors are requested as base64 float32 (5.33 bytes per number
// against 10-20 for a JSON float), so MAX_FLOATS numbers weigh about 525 KB: half of the cap,
// whatever the model.
const MAX_INPUTS = 64;
const MAX_DIMENSIONS = 3072; // the widest vector OpenAI returns (text-embedding-3-large)
const MAX_FLOATS = MAX_INPUTS * 1536; // 98 304 numbers

interface EmbeddingResult {
  model: string;
  embeddings: number[][];
  usage: Usage;
}

internalAction(OPERATION, {
  args: {
    requestId: v.string(),
    model: v.optional(v.string()),
    input: v.array(v.string()),
    dimensions: v.optional(v.int64()),
  },
  handler: async (ctx, args) => {
    const model = args.model == null ? DEFAULT_MODEL : args.model;
    const dimensions = args.dimensions == null ? undefined : args.dimensions;
    const problem = embeddingProblem(args.requestId, model, args.input, dimensions);
    if (problem !== undefined) return finish(ctx, args.requestId, OPERATION, invalid(problem));
    const key = readKey();
    if (key === undefined) return finish(ctx, args.requestId, OPERATION, missingKey());

    const body: Record<string, unknown> = { model, input: args.input, encoding_format: "base64" };
    if (dimensions !== undefined) body.dimensions = dimensions;

    const sent = await post(ctx, EMBEDDINGS_PATH, body, key);
    return finish(ctx, args.requestId, OPERATION, sent.ok ? embeddingResult(sent.result, model, args.input.length, dimensions) : sent);
  },
});

/** The vector width the model returns when `dimensions` is not given; the widest one for a model not listed. */
function nativeDimensions(model: string): number {
  if (model === "text-embedding-3-small" || model === "text-embedding-ada-002") return 1536;
  return MAX_DIMENSIONS;
}

function embeddingProblem(requestId: string, model: string, input: string[], dimensions: number | undefined): string | undefined {
  if (requestId === "") return "requestId must not be empty";
  if (model.trim() === "") return "model must not be empty";
  if (input.length === 0) return "input must have at least one text";
  if (input.length > MAX_INPUTS) return `input has ${input.length} texts: at most ${MAX_INPUTS} per call (split the batch)`;
  if (input.some((text) => text === "")) return "input must not contain an empty text";
  if (dimensions !== undefined && (dimensions < 1 || dimensions > MAX_DIMENSIONS)) {
    return `dimensions must be between 1 and ${MAX_DIMENSIONS}`;
  }
  const width = dimensions === undefined ? nativeDimensions(model) : dimensions;
  if (input.length * width > MAX_FLOATS) {
    return `${input.length} texts of ${width} numbers each is over ${MAX_FLOATS} numbers per call (the response must stay far under the 1 MiB fetch limit): send fewer texts, or ask for fewer dimensions`;
  }
  return undefined;
}

function embeddingResult(body: Record<string, unknown>, model: string, count: number, dimensions: number | undefined): Outcome<EmbeddingResult> {
  const unexpected = (why: string) => failure(200, "unexpected_response", `OpenAI's embeddings response ${why}`);
  const data = body.data;
  if (!Array.isArray(data) || data.length !== count) return unexpected(`does not have one embedding per text (${count})`);
  const embeddings: (number[] | undefined)[] = new Array(count).fill(undefined);
  for (const item of data) {
    if (!isRecord(item) || typeof item.embedding !== "string" || !Number.isInteger(item.index)) return unexpected("has an item that is not { index, embedding }");
    const index = item.index as number;
    if (index < 0 || index >= count || embeddings[index] !== undefined) return unexpected("has a repeated or out-of-range index");
    const vector = decodeFloat32(item.embedding);
    if (vector === undefined) return unexpected("has an embedding that is not base64 float32");
    embeddings[index] = vector;
  }
  const width = embeddings[0]!.length;
  if ((dimensions !== undefined && width !== dimensions) || embeddings.some((vector) => vector!.length !== width)) {
    return unexpected("has embeddings of different or unexpected sizes");
  }
  const usage = isRecord(body.usage) ? body.usage : {};
  return {
    ok: true,
    result: {
      model: typeof body.model === "string" ? body.model : model,
      embeddings: embeddings as number[][],
      usage: { promptTokens: countOf(usage.prompt_tokens), totalTokens: countOf(usage.total_tokens) },
    },
  };
}
