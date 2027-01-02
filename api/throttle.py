# -*- coding: utf-8 -*-
"""登录失败节流。

默认使用 Django 缓存框架的 default 别名：settings 未配置共享缓存时使用数据库缓存，
单进程部署也可用 LocMem；设置 CACHE_URL=redis://... 并安装 django-redis 后优先使用 Redis。
Redis 不可用时节流 fail-closed，避免绕过登录/IP 限制（见 docs/deployment.md）。

缓存键做 SHA1 摘要，避免用户名/邮箱里的特殊字符与超长键，也不把明文 IP、
用户名写进 Redis 键空间。
"""

import hashlib
import ipaddress
import time

from django.conf import settings
from django.core.cache import cache

KEY = "login:fail:%s"
RATE_KEY = "rate:%s"

# 只有直连对端属于这些网段时才采信 X-Forwarded-For；显式配置 TRUSTED_PROXY_CIDRS 可覆盖默认值。
DEFAULT_TRUSTED_PROXY_CIDRS = (
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "::1/128",
    "fc00::/7",
)


def _trusted_proxy_count():
    explicit = getattr(settings, "TRUSTED_PROXY_COUNT", None)
    if explicit is not None:
        return max(0, int(explicit))
    return (1 if getattr(settings, "BEHIND_PROXY", False) else 0) + (
        1 if getattr(settings, "INTERNAL_PROXY", False) else 0
    )


def _trusted_remote(remote):
    """直连对端是否属于可信代理网段。"""
    try:
        address = ipaddress.ip_address(remote)
    except ValueError:
        return False
    networks = getattr(settings, "TRUSTED_PROXY_CIDRS", None) or DEFAULT_TRUSTED_PROXY_CIDRS
    for raw in networks:
        try:
            if address in ipaddress.ip_network(str(raw).strip(), strict=False):
                return True
        except ValueError:
            continue
    return False


def _valid_ip(value):
    try:
        return str(ipaddress.ip_address(value.strip()))
    except ValueError:
        return None


def is_trusted_proxy(remote):
    """直连对端是否属于可信代理网段；X-Forwarded-For 与 X-Forwarded-Proto 共用同一判定。"""
    return _trusted_remote(remote)


def _client_ip(request):
    """取客户端真实 IP；按可信代理层数从 X-Forwarded-For 右侧剥离。

    从右侧按可信代理跳数取值，避免客户端伪造左侧 X-Forwarded-For 绕过限流或冒充内网 IP：
    - hops=0（直连）：忽略 X-Forwarded-For，直接取 REMOTE_ADDR；
    - 仅容器内置 nginx（INTERNAL_PROXY=1, BEHIND_PROXY=0, hops=1）：仅在 REMOTE_ADDR 为本机回环时
      信任内置 nginx 以 $remote_addr 覆盖后的 X-Forwarded-For；
    - 外层代理（BEHIND_PROXY=1）：从右数第 hops 项即外层可信代理看到的客户端 IP。
    """
    remote = request.META.get("REMOTE_ADDR", "") or ""
    hops = _trusted_proxy_count()
    if hops > 0 and _trusted_remote(remote):
        forwarded = request.META.get("HTTP_X_FORWARDED_FOR", "")
        parts = [p.strip() for p in forwarded.split(",") if p.strip()]
        # 链长不足说明请求没有经过预期数量的代理，不能从左侧取一个可伪造的地址。
        if len(parts) >= hops:
            candidate = _valid_ip(parts[-hops])
            if candidate:
                return candidate
    return remote


def _key(scope, request, username):
    ip = _client_ip(request)
    identity = "%s|%s|%s" % (scope, ip, (username or "").strip().lower())
    digest = hashlib.sha1(identity.encode("utf-8")).hexdigest()
    return KEY % digest


def client_ip(request):
    """公开的客户端 IP 解析入口；只在已配置的可信代理跳数内采用转发头。"""
    return _client_ip(request)


def blocked(scope, request, username):
    limit = getattr(settings, "LOGIN_MAX_ATTEMPTS", 8)
    if limit <= 0:
        return False
    try:
        return (cache.get(_key(scope, request, username)) or 0) >= limit
    except Exception:
        # 限流后端不可用时按“已封锁”处理，避免故障期间暴力尝试被放行。
        return True


def _increment(key, ttl):
    """先 add 建立窗口，再 incr；键恰好过期时重试一次，避免丢失首次计数。"""
    if cache.add(key, 1, ttl):
        return 1
    try:
        return cache.incr(key)
    except ValueError:
        if cache.add(key, 1, ttl):
            return 1
        try:
            return cache.incr(key)
        except ValueError:
            return 1


def fail(scope, request, username):
    try:
        return _increment(_key(scope, request, username), settings.LOGIN_LOCK_SECONDS)
    except Exception:
        return 0


def reset(scope, request, username):
    try:
        cache.delete(_key(scope, request, username))
    except Exception:
        pass


def _ip_key(scope, request):
    ip = _client_ip(request)
    identity = "%s-ip|%s" % (scope, ip)
    return KEY % hashlib.sha1(identity.encode("utf-8")).hexdigest()


def ip_blocked(scope, request):
    """同一来源 IP 跨用户名尝试的登录失败计数。"""
    limit = getattr(settings, "LOGIN_IP_MAX_ATTEMPTS", 30)
    if limit <= 0:
        return False
    try:
        return (cache.get(_ip_key(scope, request)) or 0) >= limit
    except Exception:
        return True


def ip_fail(scope, request):
    try:
        return _increment(_ip_key(scope, request), settings.LOGIN_LOCK_SECONDS)
    except Exception:
        return 0


def _rate_key(scope, request, extra="", window=60, now=None):
    """按固定时间桶生成键。

    Django 的数据库缓存 ``incr()`` 会调用 ``set()``，把过期时间重置为缓存默认
    TTL。若键不包含时间桶，只要请求持续到来，限流计数就永远不会清零。
    """
    ip = _client_ip(request)
    timestamp = _now() if now is None else now
    bucket = int(timestamp // max(1, int(window)))
    identity = "%s|%s|%s|%s" % (scope, ip, bucket, extra)
    return RATE_KEY % hashlib.sha1(identity.encode("utf-8")).hexdigest()


def _now():
    return time.time()


def too_many(scope, request, limit, window, extra=""):
    """固定窗口限流：达到上限返回 True。"""
    if limit <= 0:
        return False
    try:
        return (cache.get(_rate_key(scope, request, extra, window)) or 0) >= limit
    except Exception:
        return True


def hit(scope, request, window, extra=""):
    """记一次请求；窗口内首次写入时设置过期时间。"""
    try:
        return _increment(_rate_key(scope, request, extra, window), window)
    except Exception:
        return 0
