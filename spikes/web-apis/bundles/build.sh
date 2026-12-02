#!/usr/bin/env bash
# Bundle each SDK for a web-standard isolate (no Node built-ins). Output: ./out/<name>.js
# Usage: ./build.sh   (needs Node 22+ and network for `npm install`)
set -euo pipefail
cd "$(dirname "$0")"
npm install --no-audit --no-fund --silent
mkdir -p out .in
for spec in "stripe:stripe" "openai:openai" "resend:resend" "cloudflare:cloudflare"; do
  n=${spec%%:*}; pkg=${spec#*:}
  echo "import * as m from '$pkg'; globalThis.__sdk_$n = m;" > ".in/$n.js"
  if npx esbuild ".in/$n.js" --bundle --format=iife --platform=neutral \
      --conditions=workerd,worker,browser,import --main-fields=browser,module,main \
      --target=es2022 --outfile="out/$n.js" --log-level=error --log-limit=2; then
    echo "$n: $(wc -c < "out/$n.js") bytes"
  else
    echo "$n: bundle failed (see the esbuild output above)"
  fi
done
