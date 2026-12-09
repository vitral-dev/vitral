// React render tests. The DOM has to exist before React, react-dom, and
// Testing Library are evaluated, so the cases load only after it is registered.
import "./happy-dom";

await import("./ui-cases");
await import("./panel-cases");
await import("./logs-cases");
await import("./env-cases");
await import("./keys-cases");
await import("./sql-readers-cases");
await import("./metrics-cases");
await import("./i18n-cases");
await import("./embed-cases");
await import("./upsell-cases");
