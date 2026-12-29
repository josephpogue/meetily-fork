# The Linux image meetily's screen and script tests run in: Node, bun, Python and the locked frontend packages in
# /node_modules, where they are found from /src/frontend. Holds no source.
FROM node:22-bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git python3 tini \
 && rm -rf /var/lib/apt/lists/* && npm i -g bun@1.3.14 pnpm@9 \
 && git config --system user.name "test" && git config --system user.email "test@example.invalid"
WORKDIR /
COPY frontend/package.json frontend/pnpm-lock.yaml /
RUN pnpm install --frozen-lockfile --ignore-scripts --config.node-linker=hoisted \
 && rm -rf /package.json /pnpm-lock.yaml /root/.local/share/pnpm /root/.npm
LABEL test-gate.holds=npm
ENTRYPOINT ["/usr/bin/tini", "--"]
