// openai:createChatCompletion: one reply from a chat model (POST /v1/chat/completions).
import { missingKey, post, readKey } from "../lib/http";
import { finish } from "../lib/report";
import { type Outcome, type Usage, countOf, failure, invalid, isRecord } from "../lib/result";

const OPERATION = "openai:createChatCompletion";
const CHAT_PATH = "/v1/chat/completions";

interface ChatResult {
  content: string;
  finishReason: string;
  model: string;
  usage: Usage;
  refusal?: string;
}

const ROLE = v.union(v.literal("system"), v.literal("user"), v.literal("assistant"), v.literal("developer"));

internalAction(OPERATION, {
  args: {
    requestId: v.string(),
    model: v.string(),
    messages: v.array(v.object({ role: ROLE, content: v.string() })),
    temperature: v.optional(v.number()),
    maxCompletionTokens: v.optional(v.int64()),
    responseFormat: v.optional(v.union(v.literal("text"), v.literal("json_object"))),
  },
  handler: async (ctx, args) => {
    const problem = chatProblem(args);
    if (problem !== undefined) return finish(ctx, args.requestId, OPERATION, invalid(problem));
    const key = readKey();
    if (key === undefined) return finish(ctx, args.requestId, OPERATION, missingKey());

    const body: Record<string, unknown> = { model: args.model, messages: args.messages };
    if (args.temperature != null) body.temperature = args.temperature;
    if (args.maxCompletionTokens != null) body.max_completion_tokens = args.maxCompletionTokens;
    if (args.responseFormat != null) body.response_format = { type: args.responseFormat };

    const sent = await post(ctx, CHAT_PATH, body, key);
    return finish(ctx, args.requestId, OPERATION, sent.ok ? chatResult(sent.result) : sent);
  },
});

function chatProblem(args: {
  requestId: string;
  model: string;
  messages: unknown[];
  temperature?: number | null;
  maxCompletionTokens?: number | null;
}): string | undefined {
  if (args.requestId === "") return "requestId must not be empty";
  if (args.model.trim() === "") return "model must not be empty";
  if (args.messages.length === 0) return "messages must have at least one message";
  if (args.temperature != null && !(args.temperature >= 0 && args.temperature <= 2)) return "temperature must be between 0 and 2";
  if (args.maxCompletionTokens != null && args.maxCompletionTokens < 1) return "maxCompletionTokens must be at least 1";
  return undefined;
}

function chatResult(body: Record<string, unknown>): Outcome<ChatResult> {
  const choices = body.choices;
  const first = Array.isArray(choices) ? choices[0] : undefined;
  if (!isRecord(first) || !isRecord(first.message) || typeof first.finish_reason !== "string") {
    return failure(200, "unexpected_response", "OpenAI's response has no choices[0].message and finish_reason");
  }
  const message = first.message;
  const usage = isRecord(body.usage) ? body.usage : {};
  const result: ChatResult = {
    content: typeof message.content === "string" ? message.content : "",
    finishReason: first.finish_reason,
    model: typeof body.model === "string" ? body.model : "",
    usage: {
      promptTokens: countOf(usage.prompt_tokens),
      completionTokens: countOf(usage.completion_tokens),
      totalTokens: countOf(usage.total_tokens),
    },
  };
  if (typeof message.refusal === "string" && message.refusal !== "") result.refusal = message.refusal;
  return { ok: true, result };
}
