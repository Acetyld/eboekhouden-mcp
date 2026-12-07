# eb-mcp-server: EB MCP without windows, for a server behind an MCP gateway (src/server.rs).
#
#   docker build -f server.Dockerfile -t eb-mcp-server .        (from src-tauri)
#
# Run it with a read-only root, a volume at /data holding accounts.json, and the environment that
# src/server.rs describes (EB_MCP_TOKEN and the credentials per account). It listens on 47821.

FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked --no-default-features --bin eb-mcp-server \
    && strip target/release/eb-mcp-server

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 1000 --home-dir /data --no-create-home --shell /usr/sbin/nologin ebmcp \
    && mkdir /data && chown 1000:1000 /data && chmod 700 /data
COPY --from=build /src/target/release/eb-mcp-server /usr/local/bin/eb-mcp-server
USER 1000:1000
ENV EB_MCP_DATA=/data
VOLUME /data
EXPOSE 47821
ENTRYPOINT ["/usr/local/bin/eb-mcp-server"]
