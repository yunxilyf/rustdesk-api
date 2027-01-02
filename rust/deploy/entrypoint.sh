#!/bin/sh
# Rust 版容器入口：与 deploy/entrypoint.sh 同构（同一套环境变量、同一份 nginx 模板），
# 只把「Django 迁移 / createcachetable / 内联 python 渲染」换成二进制自带的能力：
# 表结构由首次连接自动建立，nginx 配置由 `rustdesk-api render-nginx` 渲染。
set -e

cd /app

case "$(printf '%s' "${DEBUG:-0}" | tr 'A-Z' 'a-z')" in
    1|true|yes|on) ;;
    *)
        if [ -z "${SECRET_KEY:-}" ]; then
            echo "[entrypoint] 缺少 SECRET_KEY：请在 .env 中设置至少 50 位的随机字符串。" >&2
            echo "[entrypoint] 生成：openssl rand -hex 32" >&2
            exit 1
        fi
        ;;
esac

mkdir -p /app/db /app/records /app/logs /tmp/rustdesk-api/nginx.d \
    /tmp/rustdesk-api/nginx-body /tmp/rustdesk-api/nginx-proxy \
    /tmp/rustdesk-api/nginx-fastcgi /tmp/rustdesk-api/nginx-uwsgi /tmp/rustdesk-api/nginx-scgi

# 数据库结构：空库首次连接时按 schema_v1.sql 建表，无需迁移命令；旧 Python 库可直接复用。
if [ "${RUN_MIGRATIONS:-0}" = "1" ]; then
    echo "[entrypoint] RUN_MIGRATIONS=1: Rust 版自动维护表结构，无需手动迁移。"
fi

# OIDC 登录状态每小时清理一次：二进制在非独立模式下按 CLEANUP_INTERVAL_SECONDS 起后台任务。
CLEANUP_INTERVAL="${CLEANUP_INTERVAL_SECONDS:-3600}"
case "$CLEANUP_INTERVAL" in
    ''|*[!0-9]*)
        echo "[entrypoint] 非法的 CLEANUP_INTERVAL_SECONDS: ${CLEANUP_INTERVAL}" >&2
        exit 1
        ;;
esac
export CLEANUP_INTERVAL_SECONDS="$CLEANUP_INTERVAL"

# 网页远控静态包：镜像内自带 deploy/web/rustdesk-web-*.tar.gz，
# 首次启动解压到挂载的 WEBROOT（默认 /app/webroot），已存在则跳过；WEBCLIENT_FORCE_UPDATE=1 可强制覆盖。
WEBROOT="${WEBROOT:-/app/webroot}"
export WEBROOT
if [ "${WEBCLIENT_AUTO_INSTALL:-1}" = "1" ]; then
    PKG="$(ls /app/deploy/web/rustdesk-web-*.tar.gz 2>/dev/null | head -n 1 || true)"
    if [ -n "$PKG" ]; then
        if [ "${WEBCLIENT_FORCE_UPDATE:-0}" = "1" ] || [ ! -f "$WEBROOT/web/index.html" ]; then
            echo "[entrypoint] installing web client from $PKG -> $WEBROOT/web"
            if [ "${WEBCLIENT_FORCE_UPDATE:-0}" = "1" ]; then
                /app/rustdesk-api install-web --webroot "$WEBROOT" --pkg "$PKG" --force
            else
                /app/rustdesk-api install-web --webroot "$WEBROOT" --pkg "$PKG"
            fi
        fi
    fi
fi

APP_PORT="${PORT:-21114}"
API_PORT="${API_PORT:-21115}"
export HBBS_WS="${HBBS_WS:-127.0.0.1:21118}"
export HBBR_WS="${HBBR_WS:-127.0.0.1:21119}"
# 告知服务前方有容器内置 nginx，使限流与 /api/health 按真实客户端 IP 判断。
export INTERNAL_PROXY=1

# 校验环境变量并渲染容器内置 nginx：对外一个端口同时提供 API、控制台、网页远控与 WebSocket 代理。
/app/rustdesk-api render-nginx /app/deploy/nginx.conf.template /tmp/rustdesk-api/nginx.d/default.conf
nginx -t -c /app/deploy/nginx-main.conf
nginx -c /app/deploy/nginx-main.conf
echo "[entrypoint] nginx on 0.0.0.0:${APP_PORT}, rustdesk-api on 127.0.0.1:${API_PORT}"

# 只监听回环，由同容器 nginx 对外；数据/静态/网页远控路径与 Python 容器保持一致（cwd=/app）。
export BIND_ADDR="127.0.0.1:${API_PORT}"
export STATIC_ROOT="${STATIC_ROOT:-/app/static}"
export WEBCLIENT_ROOT="${WEBCLIENT_ROOT:-$WEBROOT/web}"
exec /app/rustdesk-api
