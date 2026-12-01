#!/usr/bin/env bash
# Builds and packs the SDK packages (client/, client/auth, client/orgs, ui/auth-ui), then installs
# the tarballs into a fresh project outside the repo and checks them:
#   - tsc --noEmit (moduleResolution Bundler, skipLibCheck off) resolves every entry's types;
#   - plain Node ESM imports every entry.
# Then the developer CLI (cli/, `@vitral-dev/cli`, the `vitral dev|deploy|codegen` command): its
# own build, `npm pack`, and a second, separate consumer that installs only that tarball (with its
# esbuild dependency), runs `vitral --help` / `--version`, and bundles a tiny scene up to the HTTP
# call (no engine runs: it must fail with "cannot reach the engine").
# Publishes nothing: the packages stay `private: true` and `0.0.0` (npm refuses to publish them).
# The consumers install react, typescript, @types and esbuild from the npm registry at pinned
# versions.
#
#   scripts/sdk/pack.sh              # tarballs left in $OUT (default: a temp dir, printed)
#   OUT=/tmp/sdk-tarballs scripts/sdk/pack.sh
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
packages=(client client/orgs client/auth ui/auth-ui)
cli=cli
work=$(mktemp -d "${TMPDIR:-/tmp}/vitral-sdk.XXXXXX")
out=${OUT:-$work/tarballs}
cleanup() { rm -rf "$work/consumer" "$work/cli-consumer"; }
trap cleanup EXIT

# Never publishable by accident.
for dir in "${packages[@]}" "$cli"; do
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

(cd "$repo/scripts/sdk" && bun install --frozen-lockfile && bun build.ts)
# The CLI is an executable, not a library: its own small build (cli/build.ts -> dist/vitral.js).
(cd "$repo/$cli" && bun install --frozen-lockfile && bun run build)

mkdir -p "$out"
tarballs=()
for dir in "${packages[@]}"; do
  file=$(cd "$repo/$dir" && npm pack --silent --ignore-scripts --pack-destination "$out" | tail -n1)
  tgz="$out/$file"
  listing=$(tar -tzf "$tgz")
  # dist, license and manifest only: not sources, tests or fixtures.
  bad=$(grep -v '\.d\.ts$' <<<"$listing" | grep -E '\.test\.|/test/|\.tsx?$' || true)
  [ -z "$bad" ] || { echo "$file ships sources or tests:" >&2; echo "$bad" >&2; exit 1; }
  grep -qx 'package/LICENSE' <<<"$listing" || { echo "$file: no LICENSE" >&2; exit 1; }
  echo "packed $dir -> $tgz ($(wc -l <<<"$listing") files)"
  tarballs+=("$tgz")
done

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
echo "packed $cli -> $cli_tgz ($(wc -l <<<"$listing") files)"

cli_consumer="$work/cli-consumer"
mkdir -p "$cli_consumer/scenes/lib"
printf '{ "name": "vitral-cli-consumer", "private": true, "type": "module" }\n' >"$cli_consumer/package.json"
printf 'export const TABLE = "notes";\n' >"$cli_consumer/scenes/lib/tables.ts"
printf 'import { TABLE } from "./lib/tables.ts";\ndefineTable(TABLE, { text: v.string() });\n' >"$cli_consumer/scenes/notes.ts"
(
  cd "$cli_consumer"
  npm install --no-audit --no-fund --ignore-scripts --no-package-lock --loglevel=error "$cli_tgz"
  help=$(./node_modules/.bin/vitral --help)
  grep -q 'vitral <command>' <<<"$help" || { echo "vitral --help failed" >&2; exit 1; }
  [ "$(./node_modules/.bin/vitral --version)" = "0.0.0" ] || { echo "vitral --version is not 0.0.0" >&2; exit 1; }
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
)
echo "tarballs in $out (not published)"
