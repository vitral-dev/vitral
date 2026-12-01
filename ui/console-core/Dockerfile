# The self-host console: the Bun server in src/host and the UI built into dist/.
# Bun only: no Rust, no cargo, nothing from the engine image.
#
# The build context is ui/ (not the repo root): the console depends on ../data-browser
# (`file:` dependency). From the repo root:
#
#   docker build -f ui/console-core/Dockerfile -t vitral-console ui
#
# BuildKit reads the ignore rules from Dockerfile.dockerignore next to this file, so the
# root .dockerignore and the engine image are not involved.

ARG BUN_VERSION=1.4.4

FROM oven/bun:${BUN_VERSION} AS build
WORKDIR /src
# Bun copies the file: dependency into node_modules during install, so it goes in first.
COPY data-browser/ data-browser/
COPY console-core/package.json console-core/bun.lock console-core/
WORKDIR /src/console-core
RUN bun install --frozen-lockfile
COPY console-core/ ./
# Strict typecheck, then bundle the UI into dist/.
RUN bun run build

FROM oven/bun:${BUN_VERSION}-slim
WORKDIR /app
# The server needs only its own sources (no node_modules: it imports Bun and Node built-ins)
# and the built UI. Files stay owned by root; the process only reads them.
COPY --from=build /src/console-core/src/protocol.ts ./src/protocol.ts
COPY --from=build /src/console-core/src/server ./src/server
COPY --from=build /src/console-core/src/host ./src/host
COPY --from=build /src/console-core/dist ./dist

# Listen on every interface inside the container; Compose publishes the port on 127.0.0.1.
# CONSOLE_SESSION_SECRET has no default: the container does not start without it.
ENV NODE_ENV=production \
    CONSOLE_HOST=0.0.0.0 \
    CONSOLE_PORT=8790
USER bun
EXPOSE 8790

HEALTHCHECK --interval=10s --timeout=3s --start-period=10s --retries=3 \
    CMD ["bun", "-e", "fetch('http://127.0.0.1:' + (process.env.CONSOLE_PORT || '8790') + '/healthz').then((r) => process.exit(r.ok ? 0 : 1), () => process.exit(1))"]

CMD ["bun", "src/host/main.ts"]
