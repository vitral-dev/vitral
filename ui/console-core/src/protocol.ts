/** Constants shared by the console UI and the console server. */

/** Every `/api/*` request from the console UI carries this header with the value `1`. */
export const CONSOLE_REQUEST_HEADER = "x-vitral-console";

/** Same-origin prefix of the engine proxy. */
export const ENGINE_PROXY_PREFIX = "/api/engine";

/** Operator session endpoint. */
export const SESSION_PATH = "/api/session";

/** Plain theme cookie (`dark` or `light`). Not a session cookie. */
export const THEME_COOKIE = "vitral_console_theme";

/**
 * `<meta name="…" content="on">` in the page when the host shows the
 * Vitral Cloud links (`VITRAL_CONSOLE_CLOUD_UPSELL`). Absent: they are off.
 */
export const CLOUD_UPSELL_META = "vitral-console-cloud-upsell";
