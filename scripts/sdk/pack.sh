#!/usr/bin/env bash
# Builds and packs the SDK packages (client/, client/auth, client/orgs, ui/auth-ui), then installs
# the tarballs into a fresh project outside the repo and checks them:
#   - tsc --noEmit (moduleResolution Bundler, skipLibCheck off) resolves every entry's types;
#   - plain Node ESM imports every entry.
# Then the developer CLI (cli/, `@vitral-dev/cli`, the `vitral dev|deploy|codegen` command): its
# own build, `npm pack`, and a second, separate consumer that installs only that tarball (with its
# esbuild dependency), runs `vitral --help` / `--version`, and bundles a tiny scene up to the HTTP
# call (no engine runs: it must fail with "cannot reach the engine"); then checks the
# `@vitral-dev/cli/config` entry (Node ESM import, tsc) and a component installed through
# `vitral.config.ts`, again up to the HTTP call. Last, the members component
# (components/members, `@vitral-dev/members`): its generated server entry, `npm pack`, and the same
# consumer installs it through `vitral.config.ts` (tsc over its types, a bundle up to the HTTP call).
# The orgs component ships inside `@vitral-dev/orgs` (client/orgs, its `./component` entry): its
# generated server entry is checked in that tarball, and the CLI consumer installs it the same way
# with its `sendInvitation` hook bound.
# Publishes nothing, ever: this script only packs. The SDK packages and the members component stay
# `private: true` and `0.0.0` (npm refuses to publish them). The developer CLI is the one package
# meant for npm (`@vitral-dev/cli`, `0.1.0`, `publishConfig.access: public`); its manifest is
# checked for that, and a person publishes it by hand (no publish job, no token in this repo).
# The consumers install react, typescript, @types and esbuild from the npm registry at pinned
# versions.
#
#   scripts/sdk/pack.sh              # tarballs left in $OUT (default: a temp dir, printed)
#   OUT=/tmp/sdk-tarballs scripts/sdk/pack.sh
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
packages=(client client/orgs client/auth ui/auth-ui)
cli=cli
members=components/members
work=$(mktemp -d "${TMPDIR:-/tmp}/vitral-sdk.XXXXXX")
out=${OUT:-$work/tarballs}
cleanup() { rm -rf "$work/consumer" "$work/cli-consumer"; }
trap cleanup EXIT

# Never publishable by accident: the SDK packages and the members component stay private and 0.0.0.
for dir in "${packages[@]}" "$members"; do
  node -e '
    const p = require(process.argv[1]);
    const bad = [];
    if (p.private !== true) bad.push("private must be true");
    if (p.version !== "0.0.0") bad.push("version must stay 0.0.0");
    if (p.publishConfig) bad.push("no publishConfig");
    if (p.license !== "MIT") bad.push("license must be MIT");
    for (const s of ["prepublish", "prepublishOnly", "publish", "postpublish"]) if (p.scripts?.[s]) bad.push(`no ${s} script`);
    if (bad.length) { console.error(`${process.argv[1]}: ${bad.join(", ")}`); process.exit(1); }
  ' "$repo/$dir/package.json"
  [ -f "$repo/$dir/LICENSE" ] || { echo "$dir: LICENSE missing" >&2; exit 1; }
done

# The developer CLI is the one publishable package: @vitral-dev/cli, public, with no lifecycle
# script that could publish or build as a side effect of `npm publish` (prepublish, prepublishOnly,
# publish, postpublish, and also prepare, prepack and postpack, which run during it too).
node -e '
  const p = require(process.argv[1]);
  const bad = [];
  if (p.name !== "@vitral-dev/cli") bad.push("name must be @vitral-dev/cli");
  if (p.version !== "0.1.0") bad.push("version must be 0.1.0");
  if (p.private === true) bad.push("private must not be true");
  if (p.publishConfig?.access !== "public") bad.push("publishConfig.access must be public");
  if (p.license !== "MIT") bad.push("license must be MIT");
  if (p.bin?.vitral !== "dist/vitral.js") bad.push("bin.vitral must be dist/vitral.js");
  if (JSON.stringify(p.files) !== JSON.stringify(["dist", "LICENSE", "README.md"])) bad.push("files must be dist, LICENSE, README.md");
  if (p.repository?.url !== "git+https://github.com/vitral-dev/vitral.git" || p.repository?.directory !== "cli") bad.push("repository must be vitral-dev/vitral, directory cli");
  for (const s of ["prepublish", "prepublishOnly", "publish", "postpublish", "prepare", "prepack", "postpack"]) if (p.scripts?.[s]) bad.push(`no ${s} script`);
  if (bad.length) { console.error(`${process.argv[1]}: ${bad.join(", ")}`); process.exit(1); }
' "$repo/$cli/package.json"
[ -f "$repo/$cli/LICENSE" ] || { echo "$cli: LICENSE missing" >&2; exit 1; }

(cd "$repo/scripts/sdk" && bun install --frozen-lockfile && bun build.ts)
# The CLI is an executable, not a library: its own small build (cli/build.ts -> dist/vitral.js).
(cd "$repo/$cli" && bun install --frozen-lockfile && bun run build)
# The members component's server entry: a generated copy of scenes/members.ts (gitignored).
bun "$repo/$members/build.ts"
# The orgs component's server entry (in client/orgs): a generated copy of scenes/orgs/orgs.ts.
bun "$repo/client/orgs/build-component.ts"

mkdir -p "$out"
tarballs=()
for dir in "${packages[@]}"; do
  file=$(cd "$repo/$dir" && npm pack --silent --ignore-scripts --pack-destination "$out" | tail -n1)
  tgz="$out/$file"
  listing=$(tar -tzf "$tgz")
  # dist, license and manifest only: not sources, tests or fixtures.
  bad=$(grep -v '\.d\.ts$' <<<"$listing" | grep -E '\.test\.|/test/|\.tsx?$' || true)
  # @vitral-dev/orgs also carries the orgs component, whose server entry is a scene (checked below).
  [ "$dir" != client/orgs ] || bad=$(grep -vx 'package/server.ts' <<<"$bad" || true)
  [ -z "$bad" ] || { echo "$file ships sources or tests:" >&2; echo "$bad" >&2; exit 1; }
  grep -qx 'package/LICENSE' <<<"$listing" || { echo "$file: no LICENSE" >&2; exit 1; }
  echo "packed $dir -> $tgz ($(wc -l <<<"$listing") files)"
  tarballs+=("$tgz")
  [ "$dir" != client ] || client_tgz=$tgz
  [ "$dir" != client/orgs ] || orgs_tgz=$tgz
done

# The orgs component inside @vitral-dev/orgs: its descriptor, types, manifest and generated entry,
# which is scenes/orgs/orgs.ts byte for byte.
listing=$(tar -tzf "$orgs_tgz")
for f in component.js component.d.ts vitral.component.json server.ts; do
  grep -qx "package/$f" <<<"$listing" || { echo "$orgs_tgz: no $f (the orgs component)" >&2; exit 1; }
done
tar -xzOf "$orgs_tgz" package/server.ts | cmp -s - "$repo/scenes/orgs/orgs.ts" ||
  { echo "$orgs_tgz: server.ts is not scenes/orgs/orgs.ts" >&2; exit 1; }

consumer="$work/consumer"
mkdir -p "$consumer"
cp "$repo/scripts/sdk/consumer/check.ts" "$repo/scripts/sdk/consumer/smoke.mjs" \
  "$repo/scripts/sdk/consumer/tsconfig.json" "$consumer/"
printf '{ "name": "vitral-sdk-consumer", "private": true, "type": "module" }\n' >"$consumer/package.json"
(
  cd "$consumer"
  npm install --no-audit --no-fund --ignore-scripts --no-package-lock --loglevel=error \
    "${tarballs[@]}" \
    react@19.2.4 react-dom@19.2.4 \
    @types/react@19.2.14 @types/react-dom@19.2.3 @types/node@26.6.6 typescript@5.9.3
  ./node_modules/.bin/tsc -p tsconfig.json
  echo "tsc: the tarballs' types resolve"
  node smoke.mjs
)

# The developer CLI, in a consumer of its own (it must not depend on the SDK consumer's packages).
cli_file=$(cd "$repo/$cli" && npm pack --silent --ignore-scripts --pack-destination "$out" | tail -n1)
cli_tgz="$out/$cli_file"
listing=$(tar -tzf "$cli_tgz")
bad=$(grep -v '\.d\.ts$' <<<"$listing" | grep -E '\.test\.|/test/|/src/|\.tsx?$' || true)
[ -z "$bad" ] || { echo "$cli_file ships sources or tests:" >&2; echo "$bad" >&2; exit 1; }
grep -qx 'package/LICENSE' <<<"$listing" || { echo "$cli_file: no LICENSE" >&2; exit 1; }
grep -qx 'package/dist/vitral.js' <<<"$listing" || { echo "$cli_file: no dist/vitral.js" >&2; exit 1; }
for f in dist/config.js dist/config.d.ts; do
  grep -qx "package/$f" <<<"$listing" || { echo "$cli_file: no $f (@vitral-dev/cli/config)" >&2; exit 1; }
done
echo "packed $cli -> $cli_tgz ($(wc -l <<<"$listing") files)"

# The members component: exactly its descriptor, types, manifest, generated entry, license, README.
members_file=$(cd "$repo/$members" && npm pack --silent --ignore-scripts --pack-destination "$out" | tail -n1)
members_tgz="$out/$members_file"
listing=$(tar -tzf "$members_tgz" | sort)
expected=$(printf 'package/%s\n' LICENSE README.md component.d.ts component.js package.json server.ts vitral.component.json | sort)
[ "$listing" = "$expected" ] || {
  echo "$members_file: unexpected files:" >&2
  diff <(echo "$expected") <(echo "$listing") >&2 || true
  exit 1
}
tar -xzOf "$members_tgz" package/server.ts | cmp -s - "$repo/scenes/members.ts" ||
  { echo "$members_file: server.ts is not scenes/members.ts" >&2; exit 1; }
echo "packed $members -> $members_tgz ($(wc -l <<<"$listing") files)"

cli_consumer="$work/cli-consumer"
mkdir -p "$cli_consumer/scenes/lib"
printf '{ "name": "vitral-cli-consumer", "private": true, "type": "module" }\n' >"$cli_consumer/package.json"
printf 'export const TABLE = "notes";\n' >"$cli_consumer/scenes/lib/tables.ts"
printf 'import { TABLE } from "./lib/tables.ts";\ndefineTable(TABLE, { text: v.string() });\n' >"$cli_consumer/scenes/notes.ts"
(
  cd "$cli_consumer"
  npm install --no-audit --no-fund --ignore-scripts --no-package-lock --loglevel=error \
    "$cli_tgz" "$members_tgz" "$client_tgz" "$orgs_tgz" typescript@5.9.3
  help=$(./node_modules/.bin/vitral --help)
  grep -q 'vitral <command>' <<<"$help" || { echo "vitral --help failed" >&2; exit 1; }
  [ "$(./node_modules/.bin/vitral --version)" = "0.1.0" ] || { echo "vitral --version is not 0.1.0" >&2; exit 1; }
  # Bundles for real (esbuild from the tarball's dependency), then fails at the HTTP call: nothing
  # listens on the discard port. A bogus DATABASE_URL is set: the CLI never reads it.
  set +e
  got=$(DATABASE_URL=postgres://nobody@127.0.0.1:1/none VITRAL_ADMIN_TOKEN=pack-check-token-0123456789 \
    ./node_modules/.bin/vitral codegen --url http://127.0.0.1:9 2>&1)
  code=$?
  set -e
  [ "$code" = 1 ] && grep -q 'cannot reach the engine at http://127.0.0.1:9' <<<"$got" || {
    echo "vitral codegen smoke failed (exit $code):" >&2
    echo "$got" >&2
    exit 1
  }
  echo "cli: vitral --help, --version and a bundle run from the tarball"

  # The engine tools and the MCP server run from the tarball too: the MCP SDK and zod are
  # `dependencies`, installed next to it. `status` reports an engine nobody listens on (exit 0, it
  # explains), and `vitral mcp start` answers the MCP handshake on stdio with only protocol
  # messages on stdout.
  grep -q 'mcp start' <<<"$help" || { echo "vitral --help does not list mcp start" >&2; exit 1; }
  got=$(./node_modules/.bin/vitral status --json --url http://127.0.0.1:9 --token pack-check-token-0123456789)
  grep -q '"reachable": false' <<<"$got" || { echo "vitral status smoke failed:" >&2; echo "$got" >&2; exit 1; }
  VITRAL_BIN=$PWD/node_modules/.bin/vitral node --input-type=module -e '
    import { spawn } from "node:child_process";
    const child = spawn(process.env.VITRAL_BIN, ["mcp", "start"], {
      env: { PATH: process.env.PATH, VITRAL_URL: "http://127.0.0.1:9", VITRAL_ADMIN_TOKEN: "pack-check-token-0123456789" },
      stdio: ["pipe", "pipe", "inherit"],
    });
    let out = "";
    child.stdout.on("data", (chunk) => (out += chunk));
    const send = (m) => child.stdin.write(JSON.stringify(m) + "\n");
    send({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "pack-check", version: "0" } } });
    send({ jsonrpc: "2.0", method: "notifications/initialized" });
    send({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} });
    const timer = setTimeout(() => { console.error("vitral mcp start: no answer"); child.kill(); process.exit(1); }, 20000);
    const poll = setInterval(() => {
      const lines = out.split("\n").filter(Boolean);
      if (lines.length < 2) return;
      clearInterval(poll);
      clearTimeout(timer);
      const messages = lines.map((line) => JSON.parse(line));
      const names = messages.find((m) => m.id === 2)?.result?.tools?.map((t) => t.name) ?? [];
      for (const name of ["status", "tables", "data", "query", "functions", "run", "logs", "metrics", "env_get", "env_set"]) {
        if (!names.includes(name)) { console.error(`vitral mcp start: no tool ${name}`); child.kill(); process.exit(1); }
      }
      child.stdin.end();
      child.on("exit", (code) => process.exit(code === 0 ? 0 : 1));
    }, 50);'
  echo "cli: vitral status and vitral mcp start run from the tarball"

  # `@vitral-dev/cli/config`: plain Node ESM imports it, and its types resolve with neither the DOM
  # nor Node types (lib ES2022, types []).
  node --input-type=module -e '
    const m = await import("@vitral-dev/cli/config");
    for (const name of ["defineProject", "defineComponent", "isComponentDescriptor"]) {
      if (typeof m[name] !== "function") { console.error(`@vitral-dev/cli/config: no ${name}`); process.exit(1); }
    }'
  cat >config-check.ts <<'TS'
import { type ComponentDescriptor, defineComponent, defineProject } from "@vitral-dev/cli/config";
const hello = defineComponent<{ greeting?: string }>({ manifest: "/x/vitral.component.json", entry: "/x/server.ts" });
const d: ComponentDescriptor<{ greeting?: string }> = hello({ greeting: "hi" });
export default defineProject({ components: [d] });
TS
  printf '{ "compilerOptions": { "strict": true, "noEmit": true, "target": "ES2022", "module": "NodeNext", "moduleResolution": "NodeNext", "lib": ["ES2022"], "types": [] }, "files": ["config-check.ts"] }\n' >tsconfig.json
  ./node_modules/.bin/tsc -p tsconfig.json

  # A component installed through vitral.config.ts: the config loads under Node, the package's
  # factory imports `@vitral-dev/cli/config` from the project, and its server entry bundles, up to
  # the HTTP call.
  mkdir -p node_modules/@acme/hello
  printf '{ "name": "@acme/hello", "version": "0.1.0", "type": "module", "exports": { "./component": "./component.js" } }\n' \
    >node_modules/@acme/hello/package.json
  printf '{ "name": "hello", "package": "@acme/hello", "version": "0.1.0", "mode": "library" }\n' \
    >node_modules/@acme/hello/vitral.component.json
  printf 'import { defineComponent } from "@vitral-dev/cli/config";\nexport default defineComponent({ manifest: new URL("./vitral.component.json", import.meta.url), entry: new URL("./server.ts", import.meta.url) });\n' \
    >node_modules/@acme/hello/component.js
  printf 'defineTable("hello_items", { text: v.string() });\n' >node_modules/@acme/hello/server.ts
  printf 'import { defineProject } from "@vitral-dev/cli/config";\nimport hello from "@acme/hello/component";\nexport default defineProject({ components: [hello()] });\n' \
    >vitral.config.ts
  set +e
  got=$(VITRAL_ADMIN_TOKEN=pack-check-token-0123456789 ./node_modules/.bin/vitral codegen --url http://127.0.0.1:9 2>&1)
  code=$?
  set -e
  [ "$code" = 1 ] && grep -q 'cannot reach the engine at http://127.0.0.1:9' <<<"$got" || {
    echo "vitral codegen with vitral.config.ts failed (exit $code):" >&2
    echo "$got" >&2
    exit 1
  }
  echo "cli: @vitral-dev/cli/config imports and type-checks; vitral.config.ts installs a component"

  # @vitral-dev/members from its tarball: its types resolve, and vitral.config.ts installs it (the
  # factory loads under Node, the generated server entry bundles), up to the HTTP call.
  cat >members-check.ts <<'TS'
import { defineProject } from "@vitral-dev/cli/config";
import members from "@vitral-dev/members/component";
export default defineProject({ components: [members()] });
TS
  printf '{ "compilerOptions": { "strict": true, "noEmit": true, "target": "ES2022", "module": "NodeNext", "moduleResolution": "NodeNext", "lib": ["ES2022"], "types": [] }, "files": ["members-check.ts"] }\n' >tsconfig.members.json
  ./node_modules/.bin/tsc -p tsconfig.members.json
  cp members-check.ts vitral.config.ts
  set +e
  got=$(VITRAL_ADMIN_TOKEN=pack-check-token-0123456789 ./node_modules/.bin/vitral codegen --url http://127.0.0.1:9 2>&1)
  code=$?
  set -e
  [ "$code" = 1 ] && grep -q 'cannot reach the engine at http://127.0.0.1:9' <<<"$got" || {
    echo "vitral codegen with @vitral-dev/members failed (exit $code):" >&2
    echo "$got" >&2
    exit 1
  }
  echo "members: @vitral-dev/members type-checks and installs through vitral.config.ts"

  # @vitral-dev/orgs/component from its tarball, the same way, with its hook bound to an app function.
  cat >orgs-check.ts <<'TS'
import { defineProject } from "@vitral-dev/cli/config";
import orgs from "@vitral-dev/orgs/component";
export default defineProject({ components: [orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })] });
TS
  printf '{ "compilerOptions": { "strict": true, "noEmit": true, "target": "ES2022", "module": "NodeNext", "moduleResolution": "NodeNext", "lib": ["ES2022"], "types": [] }, "files": ["orgs-check.ts"] }\n' >tsconfig.orgs.json
  ./node_modules/.bin/tsc -p tsconfig.orgs.json
  cp orgs-check.ts vitral.config.ts
  set +e
  got=$(VITRAL_ADMIN_TOKEN=pack-check-token-0123456789 ./node_modules/.bin/vitral codegen --url http://127.0.0.1:9 2>&1)
  code=$?
  set -e
  [ "$code" = 1 ] && grep -q 'cannot reach the engine at http://127.0.0.1:9' <<<"$got" || {
    echo "vitral codegen with @vitral-dev/orgs/component failed (exit $code):" >&2
    echo "$got" >&2
    exit 1
  }
  echo "orgs: @vitral-dev/orgs/component type-checks and installs through vitral.config.ts"
)
echo "tarballs in $out (not published)"
