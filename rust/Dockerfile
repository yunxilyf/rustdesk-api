# Rust 版服务端镜像：与根目录 Dockerfile 同构（同一前端构建、同一套 nginx 配置与入口脚本约定），
# 区别只在运行时：单二进制 rustdesk-api 替代 python + gunicorn，无需迁移步骤。
# 构建（在仓库根目录）：docker build -f rust/Dockerfile -t rustdesk-api-rust:local .

FROM node:22.23.2-bookworm-slim AS console

WORKDIR /build/frontend
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend/ ./
RUN npm run build

FROM rust:1-bookworm AS api

WORKDIR /build/rust
# reqwest 走 native-tls，构建期需要 OpenSSL 头文件与 pkg-config。
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
# schema_v1.sql 与 common_passwords.txt 由 include_str! 编进二进制，必须一并复制。
COPY rust/Cargo.toml rust/Cargo.lock ./
COPY rust/src ./src
COPY rust/schema_v1.sql rust/common_passwords.txt ./
RUN cargo build --release --locked

FROM debian:bookworm-slim

ENV TZ=Asia/Shanghai \
    LANG=C.UTF-8

WORKDIR /app

# 容器内置 nginx：一个 21114 端口同时提供 API/控制台/网页远控/WS 代理。
# ca-certificates 供 OIDC 发现/取 token；libssl3 是 reqwest(native-tls) 的运行时依赖。
RUN apt-get update \
    && apt-get install -y --no-install-recommends nginx ca-certificates libssl3 tzdata \
    && rm -rf /var/lib/apt/lists/*

COPY --from=api /build/rust/target/release/rustdesk-api /app/rustdesk-api
COPY --from=console /build/static/console ./static/console/
COPY deploy/nginx-main.conf deploy/nginx.conf.template ./deploy/
COPY deploy/web ./deploy/web/
COPY rust/deploy/entrypoint.sh ./deploy/entrypoint.sh
COPY deploy/README-STANDALONE.md ./README-STANDALONE.md
RUN sed -i 's/\r$//' /app/deploy/entrypoint.sh \
    && chmod +x /app/deploy/entrypoint.sh \
    && groupadd --gid 10001 app \
    && useradd --uid 10001 --gid app --create-home --shell /usr/sbin/nologin app \
    && mkdir -p /app/webroot /app/db /app/records /app/logs \
    && chown -R app:app /app/webroot /app/db /app/records /app/logs

# 应用与 nginx 全部以非 root 运行；容器只监听 21114 等非特权端口。
USER app

EXPOSE 21114

ENTRYPOINT ["/app/deploy/entrypoint.sh"]
