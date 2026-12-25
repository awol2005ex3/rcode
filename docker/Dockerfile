# syntax=docker/dockerfile:1

# ---------- build stage ----------
FROM rust:1-bookworm AS builder

# ldap3(native-tls) 需要 OpenSSL headers；rusqlite(bundled) 用镜像自带的 cc。
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY web ./web   # 前端资源通过 include_str! 编进二进制，构建时必须存在

RUN cargo build --release --locked

# ---------- runtime stage ----------
# node 镜像自带 node / npm / npx，供 .agents/mcp.json 中 `npx -y ...` 的 stdio MCP 使用。
FROM node:22-bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    bash \
    git \
    curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 rcode

COPY --from=builder /src/target/release/rcode /usr/local/bin/rcode

ENV NODE_ENV=production \
    NPM_CONFIG_UPDATE_NOTIFIER=false \
    RCODE_HOME=/data \
    RCODE_HOST=0.0.0.0 \
    RCODE_PORT=7878

RUN mkdir -p /data /workspace && chown -R rcode:rcode /data /workspace

# 非 root 运行：HOME=/home/rcode 可写，npx 的下载缓存落在这里。
USER rcode
WORKDIR /workspace

EXPOSE 7878
VOLUME ["/data", "/workspace"]

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:7878/ >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/rcode"]
