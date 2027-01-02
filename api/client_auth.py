"""Bearer authentication for the RustDesk client API."""

import base64
import hashlib
import hmac
import secrets
from datetime import timedelta

from django.conf import settings
from django.utils import timezone

from .models_user import UserProfile
from .models_work import RustDeskToken

# token_urlsafe(32) produces 43 characters. Legacy 32-character md5 tokens are
# intentionally rejected: they were predictable and are deleted by migration.
TOKEN_LENGTH = 43
WEB_TOKEN_UUID = "web-session"


def generate_token():
    return secrets.token_urlsafe(32)


def hash_token(value: str) -> str:
    """长期令牌只保存 SHA-256 哈希，数据库泄漏无法直接得到 Bearer 明文。"""
    return hashlib.sha256(str(value).encode("utf-8")).hexdigest()


def derive_web_token(session_key: str) -> str:
    """由控制台会话密钥与服务端密钥确定性派生 Web 令牌，刷新时无需回读明文。"""
    material = getattr(settings, "SECRET_ENCRYPTION_KEY", "") or settings.SECRET_KEY
    digest = hmac.new(
        str(material).encode("utf-8"),
        b"rustdesk-api:web-token:v1:" + str(session_key).encode("utf-8"),
        hashlib.sha256,
    ).digest()
    return base64.urlsafe_b64encode(digest).decode("ascii").rstrip("=")


def bearer_value(request):
    header = request.headers.get("Authorization", "").strip()
    if not header:
        return ""
    parts = header.split(None, 1)
    if len(parts) != 2 or parts[0].lower() != "bearer":
        return ""
    return parts[1].strip()


_bearer_value = bearer_value


def issue_token(user, rid, uuid, expires_at=None, *, token_value=None):
    """为已认证用户签发客户端令牌（登录/OIDC/Web 共用）；只把哈希写入数据库。

    返回值附带 ``plain_token`` 属性供本次响应使用。普通令牌每次签发都轮换；
    Web 令牌可由调用方提供会话派生的确定性值，从而支持刷新复用。
    """
    now = timezone.now()
    value = token_value or generate_token()
    if len(value) != TOKEN_LENGTH:
        raise ValueError("client token must be 43 characters")
    expires = now + timedelta(seconds=settings.TOKEN_TTL_SECONDS)
    if expires_at is not None and expires_at < expires:
        expires = expires_at
    token, _created = RustDeskToken.objects.update_or_create(
        uid=user.id,
        rid=rid,
        defaults={
            "access_token": "",
            "token_hash": hash_token(value),
            "username": user.username[: RustDeskToken._meta.get_field("username").max_length],
            "uuid": uuid,
            "expires_at": max(expires, now + timedelta(seconds=1)),
            # 同一 (uid, rid) 重新签发时重置签发时间，绝对有效期从本次重新登录起算。
            "create_time": now,
        },
    )
    token.plain_token = value
    return token


def renewal_expires_at(now, create_time, *, ttl_seconds=None, absolute_ttl_seconds=None):
    """滑动续期后的过期时间：不超过「签发时间 + 绝对有效期」。

    返回 None 表示该令牌已达绝对上限，不再续期（按当前 expires_at 自然过期）。
    """
    ttl = settings.TOKEN_TTL_SECONDS if ttl_seconds is None else ttl_seconds
    absolute_ttl = settings.TOKEN_ABSOLUTE_TTL_SECONDS if absolute_ttl_seconds is None else absolute_ttl_seconds
    candidate = now + timedelta(seconds=max(1, ttl))
    if absolute_ttl <= 0 or create_time is None:
        return candidate
    cap = create_time + timedelta(seconds=absolute_ttl)
    if now >= cap:
        return None
    return min(candidate, cap)


def authenticate_client(request, *, renew=True):
    value = bearer_value(request)
    if len(value) != TOKEN_LENGTH:
        return None, None

    now = timezone.now()
    digest = hash_token(value)
    token = RustDeskToken.objects.filter(expires_at__gt=now, token_hash=digest).first()
    if token is None:
        # 兼容尚未完成 0028 迁移的旧行：命中后立即就地转为哈希存储。
        legacy = RustDeskToken.objects.filter(expires_at__gt=now, access_token=value).first()
        if legacy is not None:
            legacy.token_hash = digest
            legacy.access_token = ""
            legacy.save(update_fields=["token_hash", "access_token"])
            token = legacy
    if token is None:
        return None, None

    user = UserProfile.objects.filter(pk=token.uid, is_active=True).first()
    if user is None:
        return None, None

    renew_before = now + timedelta(seconds=settings.HEARTBEAT_TOKEN_REFRESH_SECONDS)
    if renew and token.uuid != WEB_TOKEN_UUID and token.expires_at is not None and token.expires_at < renew_before:
        new_expires = renewal_expires_at(now, token.create_time)
        if new_expires is not None:
            # 绑定读取时的 expires_at，避免管理员在两步之间把令牌改为过期后被续回。
            RustDeskToken.objects.filter(pk=token.pk, expires_at=token.expires_at).update(expires_at=new_expires)
    token.plain_token = value
    return token, user
