// The ways a tool call fails. All of them carry a message that is safe to show: it names the flag
// or variable to change and never contains a credential.
import { UsageError } from "../config.ts";

/** The call is well-formed but did not work: the engine refused it or cannot be reached. */
export class ToolError extends Error {
  override name = "ToolError";
  constructor(
    message: string,
    /** The HTTP status of the engine's answer; 0 when there was none. */
    readonly status: number = 0,
    /** The engine's own error code (`unknown_table`, ...), when it sent one. */
    readonly code: string = "",
    /** The message the engine's answer carried, scrubbed; empty when the answer had none (an unmounted route). */
    readonly detail: string = "",
  ) {
    super(message);
  }
}

/** The safety policy refuses the call (a remote engine, a disabled tool, a missing opt-in). */
export class SafetyError extends ToolError {
  override name = "SafetyError";
}

/** The input does not fit the tool's schema. Exit code 2 on the command line. */
export class InputError extends UsageError {
  override name = "InputError";
}

/** A credential the tool needs was not given. Exit code 2 on the command line. */
export class MissingCredentialError extends UsageError {
  override name = "MissingCredentialError";
}
