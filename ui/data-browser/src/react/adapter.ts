/**
 * The app implements this. The package does not call HTTP itself.
 *
 * `tables`, `rows`, `row`, and `count` are the read routes. `reveal` is
 * optional: the console server audits it. Without it, masked cells
 * stay masked. Writes are not a method here. Pass `DataBrowserWriteAdapter`
 * to `DataBrowser`. Without that adapter the screen stays view-only.
 *
 * Throw {@link DataBrowserRequestError} with an engine `code`. `message`
 * from the engine is Spanish and is not shown. The UI translates `code`.
 * A failed write throws {@link DataBrowserWriteError} so the screen can read
 * the status and the JSON body (`version_conflict` carries `opIndex`).
 */

import { isApiCode, type ApiCode, type Cell, type CountRequest, type CountResponse, type RowResponse, type RowsRequest, type RowsResponse, type TablesResponse } from "../core";

export interface RevealRequest {
  table: string;
  id: string;
  column: string;
}

export interface DataBrowserAdapter {
  tables(): Promise<TablesResponse>;
  rows(table: string, request: RowsRequest): Promise<RowsResponse>;
  row(table: string, id: string): Promise<RowResponse>;
  count(table: string, request: CountRequest): Promise<CountResponse>;
  /** One cell, already allowed by the server. Absent until the app wires reveal. */
  reveal?(request: RevealRequest): Promise<Cell>;
}

export class DataBrowserRequestError extends Error {
  readonly code: ApiCode;
  readonly retryAfter?: number;

  constructor(code: ApiCode, options?: { message?: string; retryAfter?: number }) {
    super(options?.message ?? code);
    this.name = "DataBrowserRequestError";
    this.code = code;
    if (options?.retryAfter !== undefined) this.retryAfter = options.retryAfter;
  }
}

export function asRequestError(error: unknown): DataBrowserRequestError {
  if (error instanceof DataBrowserRequestError) return error;
  return new DataBrowserRequestError("internal");
}

/**
 * A write that did not return `WriteResponse`. `body` is the JSON payload
 * `interpretWrite` reads. The engine message is not shown.
 */
export class DataBrowserWriteError extends DataBrowserRequestError {
  readonly status: number;
  readonly body: unknown;

  constructor(status: number, body: unknown) {
    super(codeFromBody(body));
    this.name = "DataBrowserWriteError";
    this.status = status;
    this.body = body;
  }
}

function codeFromBody(body: unknown): ApiCode {
  if (typeof body === "object" && body !== null && "error" in body) {
    const error = (body as { error?: { code?: unknown } }).error;
    if (error && isApiCode(error.code)) return error.code;
  }
  return "internal";
}
