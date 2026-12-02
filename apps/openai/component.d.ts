// Types of the "./component" entry (component.js).
import type { ComponentFactory } from "@vitral-dev/cli/config";

/** The hooks of the OpenAI app, each bound to the name of a function of your app. */
export interface OpenAiAppHooks {
  /**
   * An `internalMutation` of your app, called with `{ requestId, operation, ok, result?, error? }`
   * when an action finishes (see the README). Optional: unbound, the actions still run and their
   * outcome is only logged.
   */
  onResult?: string;
}

/** Installation options of the OpenAI app. The API key is NOT an option (OPENAI_API_KEY). */
export interface OpenAiAppOptions {
  hooks?: OpenAiAppHooks;
}

/**
 * The OpenAI app: the actions `openai:createChatCompletion` and `openai:createEmbedding`. List it
 * in `vitral.config.ts`: `defineProject({ components: [openai({ hooks: { onResult: "ai:onResult" } })] })`.
 */
declare const openai: ComponentFactory<OpenAiAppOptions>;
export default openai;
