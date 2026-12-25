# -*- coding: utf-8 -*-
"""运行时系统设置：数据库持久化 + 进程缓存。

环境变量作为默认值（未在后台改过时生效），管理员可在控制台切换。
"""

from django.conf import settings
from django.core.cache import cache

from api import secret_store
from api.models_pro import SystemSetting

CACHE_PREFIX = "syssetting:"
CACHE_TTL = 300
# 这些键落库前加密；读取时透明解密，调用方拿到的仍是明文。
SENSITIVE_KEYS = frozenset({"oidc_client_secret"})


def get_setting(key, default=None):
    """读取设置；数据库不可用时回退默认值。"""
    cached = cache.get(CACHE_PREFIX + key)
    if cached is not None:
        return _decode_for_read(key, cached, default)
    try:
        value = SystemSetting.objects.filter(key=key).values_list("value", flat=True).first()
    except Exception:
        return default
    if value is None:
        return default
    cache.set(CACHE_PREFIX + key, value, CACHE_TTL)
    return _decode_for_read(key, value, default)


def _decode_for_read(key, value, default):
    if key not in SENSITIVE_KEYS or value == "":
        return value
    try:
        return secret_store.decrypt_secret(value)
    except secret_store.SecretStoreError:
        # 运行密钥更换后旧密文不可用：按未配置处理，避免把密文当密钥发给 IdP。
        import logging

        logging.getLogger(__name__).warning("runtime setting %s cannot be decrypted", key)
        return default


def set_setting(key, value):
    raw = "" if value is None else str(value)
    stored = secret_store.encrypt_secret(raw) if key in SENSITIVE_KEYS else raw
    SystemSetting.objects.update_or_create(key=key, defaults={"value": stored})
    cache.set(CACHE_PREFIX + key, stored, CACHE_TTL)


def bool_setting(key, default=False):
    raw = get_setting(key, None)
    if raw is None:
        return default
    return str(raw).strip().lower() in ("1", "true", "yes", "on")


def allow_registration():
    """是否允许用户自助注册（默认取 settings.ALLOW_REGISTRATION）。"""
    return bool_setting("allow_registration", getattr(settings, "ALLOW_REGISTRATION", True))
