// `@vitral-dev/cli/component-globals`: the globals the CLI provides to a component's server code.
// Shipped as dist/component-globals.d.ts. Reference it from the component package's server code:
//
//   /// <reference types="@vitral-dev/cli/component-globals" />
//
// or list it in the package's tsconfig: `"types": ["@vitral-dev/cli/component-globals"]`.

/**
 * The installation options the project passed to this component (`orgs({ hooks: { … } })`), as a
 * constant: when the CLI bundles the component's server entry it replaces this identifier with the
 * options' JSON (`{}` when the project passed none). Plain JSON data, read-only. The same options
 * are stored with the deployment in clear: they never hold secrets (read those from env vars).
 */
declare const __VITRAL_OPTIONS__: Readonly<Record<string, unknown>>;
