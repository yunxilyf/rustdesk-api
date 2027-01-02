"""OIDC（Authorization Code + PKCE）登录支持。

RustDesk 客户端的登录链路：

1. ``GET /api/login-options`` 返回 ``["oidc/<按钮名称>"]``；
2. 用户点击后客户端 ``POST /api/oidc/auth``，服务端创建 state 并返回 ``{code, url}``；
3. 浏览器打开 ``url`` 完成 IdP 认证，IdP 回调 ``/api/oidc/callback``；
4. 服务端换取 token、建立本地账号，客户端轮询 ``GET /api/oidc/auth-query`` 取回
   ``access_token`` 与用户信息。

配置全部来自环境变量（见 ``docs/oidc.md``）；未配置 issuer/client_id/client_secret
时登录选项返回空数组，客户端不会显示 OIDC 按钮。
"""

from __future__ import annotations

import base64
import functools
import hashlib
import http.client
import ipaddress
import json
import logging
import re
import secrets
import socket
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import timedelta

from django.conf import settings
from django.core.cache import cache
from django.utils import timezone

from .models_pro import OidcLogin
from .models_user import UserProfile
from .settings_store import get_setting

logger = logging.getLogger(__name__)

DISCOVERY_CACHE_SECONDS = 3600
LOGIN_TTL_SECONDS = 300
COMPLETED_LOGIN_TTL_SECONDS = 60
HTTP_TIMEOUT_SECONDS = 8
HTTP_MAX_BYTES = 1024 * 1024
JWT_LEEWAY_SECONDS = 60
# 客户端轮询时靠这个子串判断“还没完成”，文案不能改。
PENDING_ERROR = "No authed oidc is found"


class OidcError(Exception):
    """OIDC 配置错误或与 IdP 交互失败。"""


def _runtime(key):
    """控制台保存的运行时配置；读取失败时退回空串。"""
    try:
        return (get_setting("oidc_" + key, "") or "").strip()
    except Exception:  # noqa: BLE001 - 数据库未就绪时退回环境变量
        return ""


def config():
    """返回当前 OIDC 配置（控制台设置优先，环境变量兜底）；未配置时返回 None。"""
    issuer = (_runtime("issuer") or getattr(settings, "OIDC_ISSUER", "") or "").strip().rstrip("/")
    client_id = (_runtime("client_id") or getattr(settings, "OIDC_CLIENT_ID", "") or "").strip()
    client_secret = (_runtime("client_secret") or getattr(settings, "OIDC_CLIENT_SECRET", "") or "").strip()
    if not (issuer and client_id and client_secret):
        return None
    label = (_runtime("label") or getattr(settings, "OIDC_BUTTON_LABEL", "") or "OIDC").strip() or "OIDC"
    scopes = (getattr(settings, "OIDC_SCOPES", "") or "openid profile email").strip()
    return {
        "issuer": issuer,
        "client_id": client_id,
        "client_secret": client_secret,
        "label": label[:32],
        "scopes": scopes,
    }


def _host_is_loopback(host):
    return host in ("localhost", "127.0.0.1", "::1")


def _resolve_safe_ip(host, allow_loopback=False):
    """解析并返回首个可安全连接的公网地址；后续连接只使用该地址。"""
    if not host:
        raise OidcError("OIDC 地址缺少主机名")
    if allow_loopback and _host_is_loopback(host):
        return host
    try:
        infos = socket.getaddrinfo(host, None, type=socket.SOCK_STREAM)
    except OSError as exc:
        raise OidcError("无法解析 OIDC 主机：{}".format(host)) from exc
    if not infos:
        raise OidcError("无法解析 OIDC 主机：{}".format(host))
    for info in infos:
        address = info[4][0]
        try:
            ip = ipaddress.ip_address(address)
        except ValueError as exc:
            raise OidcError("OIDC 主机地址非法：{}".format(address)) from exc
        if ip.is_global:
            return address
    raise OidcError("OIDC 地址不允许指向内网或保留地址")


def _check_host(host, allow_loopback=False):
    """拒绝内网、回环、链路本地与保留地址，避免管理员配置的 issuer 变成 SSRF 入口。"""
    _resolve_safe_ip(host, allow_loopback=allow_loopback)


def _validate_url(url, resolve=False):
    """只允许 HTTPS 的绝对地址；调试模式额外允许本机 HTTP。"""
    try:
        parts = urllib.parse.urlsplit(url)
    except ValueError as exc:
        raise OidcError("OIDC 地址非法") from exc
    scheme = (parts.scheme or "").lower()
    host = parts.hostname or ""
    if scheme == "https":
        pass
    elif scheme == "http" and getattr(settings, "DEBUG", False) and _host_is_loopback(host):
        pass
    else:
        raise OidcError("OIDC 地址必须使用 HTTPS")
    if parts.username or parts.password:
        raise OidcError("OIDC 地址不能包含用户名或密码")
    if not host:
        raise OidcError("OIDC 地址缺少主机名")
    if resolve:
        _check_host(host, allow_loopback=(scheme == "http"))


def validate_url(url, resolve=False):
    """保存配置与运行时共用同一套地址校验，避免前端/文档提示与后端不一致。"""
    _validate_url(url, resolve=resolve)


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """跟随重定向前重新校验目标，防止公网地址 302 到内网。"""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        _validate_url(newurl, resolve=True)
        if _url_origin(newurl) != _url_origin(req.full_url):
            # urllib 默认把除 Content-Length/Content-Type 外的头原样带给新地址，
            # 跨源跳转必须剥掉 Authorization，且不再重放带凭据的请求体。
            for store in (req.headers, req.unredirected_hdrs):
                for key in [k for k in store if k.lower() == "authorization"]:
                    del store[key]
            if code in (307, 308) and req.data is not None:
                return None
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def _url_origin(url):
    parts = urllib.parse.urlsplit(url)
    scheme = (parts.scheme or "").lower()
    port = parts.port or (443 if scheme == "https" else 80)
    return (scheme, (parts.hostname or "").lower(), port)


class _PinnedHTTPSConnection(http.client.HTTPSConnection):
    """把 TCP 连接到已校验的 IP，同时仍用原主机名完成 TLS SNI 与证书校验。"""

    def __init__(self, host, port=None, *, pinned_ip, server_hostname, **kwargs):
        self._pinned_ip = pinned_ip
        self._server_hostname = server_hostname
        super().__init__(host, port, **kwargs)

    def connect(self):
        sock = socket.create_connection((self._pinned_ip, self.port), self.timeout, self.source_address)
        self.sock = self._context.wrap_socket(sock, server_hostname=self._server_hostname)


class _PinnedHTTPSHandler(urllib.request.HTTPSHandler):
    """请求时复用校验阶段解析出的 IP，避免 DNS 重绑定把连接导向内网。"""

    def https_open(self, req):
        parts = urllib.parse.urlsplit(req.full_url)
        host = parts.hostname or ""
        pinned_ip = _resolve_safe_ip(host, allow_loopback=False)
        factory = functools.partial(_PinnedHTTPSConnection, pinned_ip=pinned_ip, server_hostname=host)
        return self.do_open(factory, req)


def _http_json(url, data=None, headers=None):
    _validate_url(url, resolve=True)
    body = None
    request_headers = dict(headers or {})
    if data is not None:
        body = urllib.parse.urlencode(data).encode("utf-8")
        request_headers["Content-Type"] = "application/x-www-form-urlencoded"
    request = urllib.request.Request(url, data=body, headers=request_headers, method="POST" if body else "GET")
    try:
        opener = urllib.request.build_opener(
            urllib.request.ProxyHandler({}),
            _SafeRedirectHandler(),
            _PinnedHTTPSHandler(),
        )
        with opener.open(request, timeout=HTTP_TIMEOUT_SECONDS) as response:
            content = response.read(HTTP_MAX_BYTES + 1)
            if len(content) > HTTP_MAX_BYTES:
                raise OidcError("OIDC 返回内容过大")
            raw = content.decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        detail = exc.read(1024).decode("utf-8", "replace")[:300]
        # 上游错误正文只记录在服务端日志，不回显给浏览器。
        logger.warning("OIDC upstream HTTP %s: %s", exc.code, detail)
        raise OidcError("OIDC 请求失败：HTTP {}".format(exc.code)) from exc
    except OidcError:
        raise
    except Exception as exc:  # noqa: BLE001 - 网络错误统一转成可展示的 OidcError
        raise OidcError("OIDC 请求失败：{}".format(exc)) from exc
    try:
        return json.loads(raw)
    except ValueError as exc:
        raise OidcError("OIDC 返回内容不是 JSON") from exc


def discovery(cfg):
    """读取并缓存 OIDC discovery 文档。"""
    cache_key = "oidc:discovery:{}".format(cfg["issuer"])
    cached = cache.get(cache_key)
    if cached:
        return cached
    meta = _http_json(cfg["issuer"] + "/.well-known/openid-configuration")
    if not meta.get("authorization_endpoint") or not meta.get("token_endpoint"):
        raise OidcError("OIDC discovery 缺少 authorization_endpoint 或 token_endpoint")
    for key in ("authorization_endpoint", "token_endpoint", "userinfo_endpoint", "jwks_uri"):
        endpoint = meta.get(key)
        if endpoint:
            _validate_url(endpoint)
    cache.set(cache_key, meta, DISCOVERY_CACHE_SECONDS)
    return meta


def redirect_uri(cfg, api_domain=""):
    """回调地址：优先 OIDC_REDIRECT_URI，否则用客户端上报的 API 域名拼接。"""
    configured = (getattr(settings, "OIDC_REDIRECT_URI", "") or "").strip()
    if configured:
        return configured
    base = (api_domain or "").strip().rstrip("/")
    if not base.startswith(("http://", "https://")):
        raise OidcError("无法确定 OIDC 回调地址，请设置 OIDC_REDIRECT_URI")
    return base + "/api/oidc/callback"


def _pkce_challenge(verifier):
    digest = hashlib.sha256(verifier.encode("utf-8")).digest()
    return base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")


def authorization_url(cfg, callback, state, verifier):
    meta = discovery(cfg)
    params = {
        "response_type": "code",
        "client_id": cfg["client_id"],
        "redirect_uri": callback,
        "scope": cfg["scopes"],
        "state": state,
        "nonce": state,
        "code_challenge": _pkce_challenge(verifier),
        "code_challenge_method": "S256",
    }
    endpoint = meta["authorization_endpoint"]
    separator = "&" if "?" in endpoint else "?"
    return endpoint + separator + urllib.parse.urlencode(params)


def exchange_code(cfg, code, callback, verifier):
    meta = discovery(cfg)
    payload = {
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": callback,
        "client_id": cfg["client_id"],
        "client_secret": cfg["client_secret"],
    }
    if verifier:
        payload["code_verifier"] = verifier
    return _http_json(meta["token_endpoint"], data=payload)


def _b64url_decode(value):
    value += "=" * (-len(value) % 4)
    return base64.urlsafe_b64decode(value.encode("ascii"))


def _jwt_parts(token):
    parts = token.split(".")
    if len(parts) != 3:
        raise OidcError("ID Token 格式非法")
    try:
        header = json.loads(_b64url_decode(parts[0]).decode("utf-8"))
        claims = json.loads(_b64url_decode(parts[1]).decode("utf-8"))
        signature = _b64url_decode(parts[2])
    except Exception as exc:  # noqa: BLE001 - 统一转成 OIDC 错误
        raise OidcError("ID Token 无法解析") from exc
    if not isinstance(header, dict) or not isinstance(claims, dict):
        raise OidcError("ID Token 内容非法")
    return header, claims, signature


def _jwks(cfg, meta):
    uri = meta.get("jwks_uri")
    if not uri:
        raise OidcError("OIDC discovery 缺少 jwks_uri，无法校验 ID Token")
    _validate_url(uri)
    cache_key = "oidc:jwks:{}".format(uri)
    cached = cache.get(cache_key)
    if cached:
        return cached
    data = _http_json(uri)
    keys = data.get("keys") if isinstance(data, dict) else None
    if not isinstance(keys, list) or not keys:
        raise OidcError("OIDC JWKS 为空")
    cache.set(cache_key, keys, DISCOVERY_CACHE_SECONDS)
    return keys


def _rsa_public_key(jwk):
    """把 JWK 的 RSA 公钥参数还原成可验签对象。"""
    if jwk.get("kty") != "RSA":
        raise OidcError("不支持的 ID Token 签名密钥类型")
    try:
        n = int.from_bytes(_b64url_decode(str(jwk["n"])), "big")
        e = int.from_bytes(_b64url_decode(str(jwk["e"])), "big")
        from cryptography.hazmat.primitives.asymmetric.rsa import RSAPublicNumbers

        return RSAPublicNumbers(e, n).public_key()
    except Exception as exc:  # noqa: BLE001 - 非法 JWK 一律拒绝
        raise OidcError("OIDC JWKS 公钥非法") from exc


def _verify_id_token(cfg, token, nonce, meta):
    """校验 ID Token 的签名与标准声明，拒绝仅 base64 解码的伪造声明。"""
    header, claims, signature = _jwt_parts(token)
    alg = header.get("alg")
    if alg not in ("RS256", "RS384", "RS512"):
        raise OidcError("不支持的 ID Token 签名算法")
    keys = _jwks(cfg, meta)
    kid = header.get("kid")
    candidates = [key for key in keys if isinstance(key, dict) and key.get("kty") == "RSA"]
    if kid:
        candidates = [key for key in candidates if key.get("kid") == kid]
    elif len(candidates) != 1:
        raise OidcError("ID Token 缺少 kid，无法选择签名密钥")
    if not candidates:
        raise OidcError("OIDC JWKS 中找不到匹配的签名密钥")
    try:
        from cryptography.exceptions import InvalidSignature
        from cryptography.hazmat.primitives import hashes
        from cryptography.hazmat.primitives.asymmetric import padding

        digest = {"RS256": hashes.SHA256(), "RS384": hashes.SHA384(), "RS512": hashes.SHA512()}[alg]
        signing_input = ".".join(token.split(".")[:2]).encode("ascii")
        verified = False
        for jwk in candidates:
            try:
                _rsa_public_key(jwk).verify(signature, signing_input, padding.PKCS1v15(), digest)
                verified = True
                break
            except InvalidSignature:
                continue
        if not verified:
            raise OidcError("ID Token 签名校验失败")
    except OidcError:
        raise
    except Exception as exc:  # noqa: BLE001 - 缺少依赖或密钥异常
        raise OidcError("无法校验 ID Token 签名：{}".format(exc)) from exc

    issuer = (cfg.get("issuer") or "").rstrip("/")
    if str(claims.get("iss") or "").rstrip("/") != issuer:
        raise OidcError("ID Token 的 issuer 不匹配")
    audience = claims.get("aud")
    audiences = audience if isinstance(audience, list) else [audience]
    if cfg.get("client_id") not in audiences:
        raise OidcError("ID Token 的 audience 不匹配")
    azp = claims.get("azp")
    if azp is not None and str(azp) != cfg.get("client_id"):
        raise OidcError("ID Token 的 azp 不匹配")
    if len({str(a) for a in audiences}) > 1 and azp is None:
        raise OidcError("ID Token 缺少 azp")
    now = int(time.time())
    try:
        expires = int(claims.get("exp"))
    except (TypeError, ValueError) as exc:
        raise OidcError("ID Token 缺少过期时间") from exc
    if expires < now - JWT_LEEWAY_SECONDS:
        raise OidcError("ID Token 已过期")
    not_before = claims.get("nbf")
    if not_before is not None:
        try:
            if int(not_before) > now + JWT_LEEWAY_SECONDS:
                raise OidcError("ID Token 尚未生效")
        except (TypeError, ValueError) as exc:
            raise OidcError("ID Token 生效时间非法") from exc
    issued = claims.get("iat")
    if issued is not None:
        try:
            if int(issued) > now + JWT_LEEWAY_SECONDS:
                raise OidcError("ID Token 签发时间非法")
        except (TypeError, ValueError) as exc:
            raise OidcError("ID Token 签发时间非法") from exc
    if nonce is not None and claims.get("nonce") != nonce:
        raise OidcError("ID Token 的 nonce 不匹配")
    if not str(claims.get("sub") or "").strip():
        raise OidcError("ID Token 缺少 sub 声明")
    return claims


def fetch_claims(cfg, tokens, nonce=None):
    meta = discovery(cfg)
    claims = {}
    id_token = tokens.get("id_token")
    if id_token:
        claims.update(_verify_id_token(cfg, id_token, nonce, meta))
    endpoint = meta.get("userinfo_endpoint")
    access_token = tokens.get("access_token") or ""
    if endpoint and access_token:
        userinfo = _http_json(endpoint, headers={"Authorization": "Bearer {}".format(access_token)})
        if not isinstance(userinfo, dict):
            raise OidcError("OIDC userinfo 返回内容非法")
        if claims.get("sub") and userinfo.get("sub") and claims["sub"] != userinfo["sub"]:
            raise OidcError("OIDC userinfo 与 ID Token 的 sub 不一致")
        claims.update(userinfo)
    if not claims.get("sub"):
        raise OidcError("OIDC 未返回 sub 声明，无法建立账号")
    return claims


def username_from_claims(claims):
    configured = (getattr(settings, "OIDC_USERNAME_CLAIM", "") or "preferred_username").strip()
    keys = [configured, "preferred_username", "email", "name", "sub"]
    raw = ""
    for key in keys:
        if not key:
            continue
        value = claims.get(key)
        if value:
            raw = str(value)
            break
    if "@" in raw:
        raw = raw.split("@", 1)[0]
    raw = re.sub(r"[^0-9A-Za-z._-]", "", raw).strip("._-")[:40]
    return raw or "oidc-" + secrets.token_hex(3)


def _unique_username(base):
    candidate = base[:50]
    index = 1
    while UserProfile.objects.filter(username=candidate).exists():
        suffix = "-{}".format(index)
        candidate = base[: 50 - len(suffix)] + suffix
        index += 1
    return candidate


def _claim_flag(claims, key):
    """把 IdP 的布尔类 claim（true/false 或字符串）解析为 bool；缺失即 False。"""
    value = claims.get(key)
    if isinstance(value, bool):
        return value
    if isinstance(value, (int, float)):
        return value == 1
    if isinstance(value, str):
        return value.strip().lower() in ("true", "1", "yes")
    return False


def user_payload(user):
    """客户端 AuthBody.user 要求的字段；info 必须存在（Rust 侧无默认值）。"""
    return {
        "name": user.username,
        "display_name": user.display_name or user.username,
        "avatar": user.avatar or "",
        "email": user.email or "",
        "note": user.note or "",
        "status": 1 if user.status is None else int(user.status),
        "info": {},
        "is_admin": bool(user.is_admin),
        "third_auth_type": "oidc",
    }


def cleanup_expired():
    """删除过期的 OIDC 待登录/已完成记录，返回删除条数。"""
    now = timezone.now()
    pending_cutoff = now - timedelta(seconds=LOGIN_TTL_SECONDS * 2)
    completed_cutoff = now - timedelta(seconds=COMPLETED_LOGIN_TTL_SECONDS * 2)
    pending, _ = OidcLogin.objects.filter(created_at__lt=pending_cutoff).delete()
    completed, _ = OidcLogin.objects.filter(completed_at__lt=completed_cutoff).delete()
    return pending + completed


def render_page(title, message, status=200):
    """回调页：给浏览器看的极简结果页。"""
    from django.http import HttpResponse
    from django.utils.html import escape

    html = """<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><title>{title}</title>
<style>
body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;
background:#0b1220;color:#e6edf7;font:16px/1.6 -apple-system,"Segoe UI",sans-serif}}
.card{{max-width:420px;padding:32px 36px;border-radius:16px;background:#131c2e;
box-shadow:0 18px 40px rgba(0,0,0,.35);text-align:center}}
h1{{margin:0 0 12px;font-size:20px}}p{{margin:0;color:#9fb0c9}}
</style></head><body><div class="card"><h1>{title}</h1><p>{message}</p></div></body></html>"""
    return HttpResponse(
        html.format(title=escape(title), message=escape(message)),
        status=status,
        content_type="text/html; charset=utf-8",
    )
