# Writing a Vitral component

A component is an npm package that ships its own **unit** of a deploy: server code (tables,
functions, routes, crons) under a name of its own, a manifest, and the install options the project
chose. This page is for the person writing one. The engine's exact contract is in
[admin.md](operations/admin.md#components); how the CLI bundles and sends units is in
[cli/README.md](../cli/README.md#components). This page does not repeat them.

Two first-party packages in this repository are the worked examples:
[`@vitral-dev/members`](../components/members/) (no options, `legacyNames`, `conflicts`) and
[`@vitral-dev/orgs`](../client/orgs/) (a shared table, a required hook, `__VITRAL_OPTIONS__`). Both
are `private` at `0.0.0` for now, so you consume them from a workspace link, not from the registry.

## What a component is

A package with three pieces:

1. **`vitral.component.json`**, the manifest: the component's name, its mode, what it declares.
2. **A `./component` entry** that default-exports `defineComponent({ manifest, entry, optionKeys? })`.
   It is the factory a project calls in its config. It holds no server code.
3. **A server entry** (`entry`, `.ts` or `.js`): the scene code, written like the scenes of an app.
   The CLI bundles it into its own script and sends it as its own unit.

## How a project installs one

```sh
npm i @acme/hello        # or bun add / pnpm add; @vitral-dev/cli is a peer dependency
```

```ts
// vitral.config.ts
import { defineProject } from "@vitral-dev/cli/config";
import hello from "@acme/hello/component";

export default defineProject({ components: [hello()] });
```

That is all. `vitral deploy` and `vitral dev` send one unit per listed component, in config order,
then the app. It needs an engine in push mode. The shipped examples install the same way:
`members()` and `orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })`.

## A minimal skeleton

Four files: `package.json`, `vitral.component.json`, `component.js`, `server.ts`.

```json
// package.json (the parts that matter)
{
  "name": "@acme/hello",
  "version": "0.1.0",
  "type": "module",
  "exports": { "./component": "./component.js", "./package.json": "./package.json" },
  "files": ["component.js", "vitral.component.json", "server.ts"],
  "peerDependencies": { "@vitral-dev/cli": "*" }
}
```

```json
// vitral.component.json
{
  "name": "hello",
  "package": "@acme/hello",
  "version": "0.1.0",
  "mode": "library",
  "engine": { "requires": ["components-v1"] }
}
```

```js
// component.js
import { defineComponent } from "@vitral-dev/cli/config";

export default defineComponent({
  manifest: new URL("./vitral.component.json", import.meta.url),
  entry: new URL("./server.ts", import.meta.url),
  optionKeys: [], // this component takes no options; any key is an error
});
```

```ts
// server.ts: everything is in the namespace "hello"
defineTable("hello_notes", { text: v.string(), createdAt: v.number() });

mutation("hello:add", {
  args: { tenantId: v.string(), text: v.string() },
  access: "member", // needs a `members` table: the members scene, `@vitral-dev/members` or `@vitral-dev/orgs`
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("hello_notes", { id, tenantId: args.tenantId, text: args.text, createdAt: ctx.now() });
    return { id };
  },
});
```

`import.meta.url` is what lets the CLI find the package wherever the package manager put it. Keep
`manifest` and `entry` inside the package and list them in `files`. Always import a component **by
package name** in the project config, never by relative path: the CLI rejects a relative import
("import the component by package name"). A workspace package works once it is linked into
`node_modules`.

## Namespace rules

The manifest `name` is the component's namespace: a lowercase letter, then lowercase letters or
digits, up to 32 (so no `_` or `-`; not `app`, `auth`, `vitral`, `http`, `migration`, `admin` or
`system`). The engine checks every declaration against it when it loads the deploy:

| what | allowed |
|---|---|
| functions | `<name>:<fn>`, or an exact name listed in `legacyNames` |
| tables (and their indexes, search and vector indexes) | `<name>` or `<name>_…`, or a table listed as `"shared"` in `tables` |
| `httpAction` routes | under `/http/<name>/` |
| crons and migrations | `<name>.<cron>` |

Also refused, each with a 400 `component_load_error` and nothing changed:

- two units declaring the same function, table, index, route, cron or migration;
- the app, or another component, declaring anything inside your namespace, including your
  `"shared"` tables and `legacyNames` (so an app that wants to adapt your component binds a
  [hook](#options-and-hooks) instead of registering a function in your namespace);
- two installed components sharing a `"shared"` table or a legacy name, and a `"shared"` table or
  legacy name of one component that sits inside another component's namespace;
- an installed component listed in your `conflicts`.

`@vitral-dev/members` keeps its four old function names (`memberAdd`, …) through `legacyNames` and
lists `conflicts: ["orgs"]`, because `@vitral-dev/orgs` writes the same `members` rows. `orgs`
declares `"tables": { "members": "shared" }` because that table is outside its `orgs_*` prefix.

## Manifest fields

| key | notes |
|---|---|
| `name`, `package`, `version` | required. `name` equals the unit name; `package` and `version` are non-empty strings without spaces |
| `mode` | required: `library` or `isolated`. See [what is enforced](#what-is-and-is-not-enforced) |
| `schemaVersion` | optional non-negative integer; stored, no migration logic yet |
| `engine.requires` | capabilities the engine must announce; today only `components-v1`. An unknown one fails the deploy |
| `legacyNames`, `tables`, `conflicts` | as above; `tables` values are `"shared"` or `"hidden"` (`hidden` is stored only) |
| `env` | `{ name \| pattern, required?, secret? }`. A pattern has one `*`, after its first character. `required` applies only to an exact name; a required one that is unset fails the deploy |
| `hooks` | `{ name, kind, optional?, args? }`: see below |
| `exports` | checked against the namespace, then stored; not acted on yet |
| `load` | stored only; not acted on yet |

Every number in the manifest and in the options must be an integer (a `1.5` is refused), and no
string may contain NUL.

## Options and hooks

A project passes options when it calls your factory: `orgs({ hooks: { … } })`. List the keys you
accept in `optionKeys`; the CLI rejects any other. Options are plain JSON (integers only, at most
64 KiB), stored in clear, returned by `GET /admin/components`, and inlined in your bundle.
**Never put a secret in options.** Declare an `env` variable in the manifest and read it with
`process.env`; the project sets it with `vitral env set`.

A **hook** is an app function your component calls. Declare it in the manifest and let the project
bind it:

```json
"hooks": [{ "name": "sendInvitation", "kind": "internalAction", "optional": false,
            "args": { "tenantId": "string", "email": "string", "token": "string", "resend": "boolean" } }]
```

`kind` is `internalAction` or `internalMutation`. `args` types are `string`, `number`, `boolean`
or `any`, with `?` for a field that may be absent or null (the bound function must declare it as
`v.optional(…)`; see [admin.md](operations/admin.md#options-and-hooks)). A hook that is not `optional` must be bound,
or the deploy fails. The project binds it in the config, to an app function of that kind whose
`args` accept what you send: `orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })`.

Your server code reads the options as `__VITRAL_OPTIONS__`, a constant the CLI replaces with the
options' JSON (`{}` when there are none) when it bundles your entry:

```ts
/// <reference types="@vitral-dev/cli/component-globals" />
const hooks = (__VITRAL_OPTIONS__.hooks ?? {}) as Record<string, string>;
// later, in a mutation: await ctx.scheduler.runAt(ctx.now(), hooks.sendInvitation, { … });
```

If the same file must also run as a plain scene from `SCENES_DIR` (as `scenes/orgs/orgs.ts` does,
whose copy is the `orgs` server entry), the identifier does not exist there. Guard it with `typeof`
and fall back to a default name (`__VITRAL_OPTIONS__` is typed `| undefined` in `scenes/vitral.d.ts`):

```ts
const hook =
  typeof __VITRAL_OPTIONS__ !== "undefined" &&
  typeof __VITRAL_OPTIONS__?.hooks?.sendInvitation === "string" &&
  __VITRAL_OPTIONS__.hooks.sendInvitation !== ""
    ? __VITRAL_OPTIONS__.hooks.sendInvitation
    : "orgs:sendInvitation";
```

Type resolution for `@vitral-dev/cli/component-globals` needs `"moduleResolution"` set to
`node16`, `nodenext` or `bundler` in the package's tsconfig.

## What is and is not enforced

Both `mode` values (`library`, `isolated`) are accepted and get the **same** checks, and every check
runs **at load time only**. After a successful deploy:

- a function of any unit can still read and write any table;
- every unit sees the same `process.env`;
- hook bindings are not enforced: the component calls the bound name itself, and nothing stops it
  from calling another function;
- `exports` and `load` do nothing yet.

So a component is packaging plus namespace checks, not a sandbox. Do not describe it to your users
as isolated from the app's data or secrets, and do not rely on the engine to keep your tables
private. Its functions still declare `access` like any scene.

## Try it

From a project that lists the component (flags and `VITRAL_ADMIN_TOKEN`: `cli/README.md`):

```sh
vitral dev       # deploys, then again on each save
vitral deploy    # one-shot
```

`vitral deploy` prints one summary line per component, from what the engine reports (`vitral dev`
does not):
`component orgs@0.0.0 (library, @vitral-dev/orgs): 9 public functions: orgs:create, …`. Then check
the engine's view:

- `GET /admin/components`: manifest fields, `env` with a `set` flag per variable, the options as
  sent, and each hook's `target`;
- `GET /admin/functions`: every function with a `unit` field (`app` or your component's name).

When a deploy is refused, the 400 `component_load_error` message names the unit, the declaration
and the rule. A change to your `./component` descriptor (for example `optionKeys`) needs a restart
of `vitral dev`; the manifest and server code are read again on each build.
