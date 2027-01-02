#!/usr/bin/env bash
# 安装预构建 Web 客户端：备份旧目录并解压到 <webroot>/web
set -euo pipefail

WEBROOT="${1:-/opt/rustdesk-api/webroot}"
PKG="${2:-$(cd "$(dirname "$0")" && pwd)/web/rustdesk-web-1.5.5.tar.gz}"

[[ -f "$PKG" ]] || { echo "找不到安装包：$PKG" >&2; exit 1; }
[[ -f "$PKG.sha256" ]] || { echo "找不到校验文件：$PKG.sha256" >&2; exit 1; }
(cd "$(dirname "$PKG")" && sha256sum -c "$(basename "$PKG").sha256") || {
  echo "安装包校验失败：$PKG" >&2; exit 1
}
# 预构建包来自第三方构建链，解压前拒绝绝对路径、上级目录、符号链接和设备节点。
if tar -tzf "$PKG" | grep -Eq '(^/|(^|/)\.\.(/|$)|^[A-Za-z]:)'; then
  echo "安装包包含不安全的路径：$PKG" >&2; exit 1
fi
if tar -tvzf "$PKG" | grep -Eq '^[^d-]'; then
  echo "安装包包含链接或特殊文件：$PKG" >&2; exit 1
fi
mkdir -p "$WEBROOT"

if [[ -d "$WEBROOT/web" ]]; then
  BACKUP="$WEBROOT/web.bak-$(date +%Y%m%d%H%M%S)"
  mv "$WEBROOT/web" "$BACKUP"
  echo "已备份旧站点到 $BACKUP"
fi

mkdir -p "$WEBROOT/web"
tar --no-same-owner --no-same-permissions -xzf "$PKG" -C "$WEBROOT/web"
chmod -R u=rwX,go=rX "$WEBROOT/web"
echo "已安装到 $WEBROOT/web"
