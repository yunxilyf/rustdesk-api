# -*- coding: utf-8 -*-
"""第三方登录密钥与临时访问令牌的静态加密。

数据库只保存密文。新密文使用 ``enc:v2:<kid>:<token>``，主密钥来自
``SECRET_ENCRYPTION_KEY``（未配置时才退回 ``SECRET_KEY``）；密文携带 ``kid``
便于用 ``SECRET_ENCRYPTION_OLD_KEYS`` 平滑轮换。旧版本 ``enc:v1:`` 密文仍可用
当时的派生方式解密，升级迁移会逐步换成 v2。
旧版本遗留的明文值仍可读取，迁移命令会将其转换为密文。
"""

import base64
import hashlib

from cryptography.fernet import Fernet, InvalidToken
from django.conf import settings

LEGACY_PREFIX = "enc:v1:"
PREFIX = "enc:v2:"
ENCRYPTED_PREFIX = "enc:v"
_KDF_DOMAIN = "rustdesk-api:secret-store:"
_KID_LENGTH = 16


class SecretStoreError(Exception):
    """密文无法解密（通常是运行密钥被更换）。"""


def _material(value) -> str:
    if isinstance(value, bytes):
        return value.decode("utf-8", "replace")
    return str(value or "")


def _fernet(material: str, version: str) -> Fernet:
    if not material:
        raise SecretStoreError("secret storage key is not configured")
    digest = hashlib.sha256((_KDF_DOMAIN + version + ":" + material).encode("utf-8")).digest()
    return Fernet(base64.urlsafe_b64encode(digest))


def _kid(material: str) -> str:
    return hashlib.sha256((_KDF_DOMAIN + "v2:" + material).encode("utf-8")).hexdigest()[:_KID_LENGTH]


def _old_key_list() -> list[str]:
    raw = getattr(settings, "SECRET_ENCRYPTION_OLD_KEYS", ()) or ()
    if isinstance(raw, str):
        raw = raw.split(",")
    return [text for item in raw if (text := _material(item).strip())]


def _current_material() -> str:
    material = _material(getattr(settings, "SECRET_ENCRYPTION_KEY", "")).strip()
    if not material:
        material = _material(getattr(settings, "SECRET_KEY", "")).strip()
    if not material:
        raise SecretStoreError("secret storage key is not configured")
    return material


def _v2_materials() -> list[str]:
    """Current key first, then old keys (deduplicated)."""
    materials = [_current_material()]
    for old in _old_key_list():
        if old not in materials:
            materials.append(old)
    return materials


def _legacy_materials() -> list[str]:
    """v1 was derived from SECRET_ENCRYPTION_KEY when set, otherwise SECRET_KEY."""
    materials = []
    for name in ("SECRET_ENCRYPTION_KEY", "SECRET_KEY"):
        text = _material(getattr(settings, name, "")).strip()
        if text and text not in materials:
            materials.append(text)
    return materials


def _ciphertext_body(token: str) -> bool:
    return bool(token) and all(ch.isascii() and (ch.isalnum() or ch in "-_=") for ch in token)


def is_encrypted(value):
    """严格识别合法 v1/v2 密文；恰好以 enc:v 开头的普通文本仍是明文。"""
    if not isinstance(value, str):
        return False
    if value.startswith(LEGACY_PREFIX):
        return _ciphertext_body(value[len(LEGACY_PREFIX) :])
    if value.startswith(PREFIX):
        kid, sep, token = value[len(PREFIX) :].partition(":")
        return (
            bool(sep)
            and len(kid) == _KID_LENGTH
            and all(c in "0123456789abcdefABCDEF" for c in kid)
            and _ciphertext_body(token)
        )
    return False


def needs_rotation(value):
    """判断值是否尚未使用当前主密钥的 v2 密文（空值不算）。"""
    text = _material(value)
    if not text:
        return False
    if not is_encrypted(text) or text.startswith(LEGACY_PREFIX):
        return True
    kid = text[len(PREFIX) :].partition(":")[0]
    return kid != _kid(_current_material())


def encrypt_secret(value):
    """空值保持为空；已加密值不重复加密，新密文统一使用当前 v2 主密钥。"""
    text = "" if value is None else str(value)
    if not text or is_encrypted(text):
        return text
    material = _current_material()
    token = _fernet(material, "v2").encrypt(text.encode("utf-8")).decode("ascii")
    return "{}:{}:{}".format(PREFIX.rstrip(":"), _kid(material), token)


def _decrypt_legacy(token: str) -> str:
    encoded = token.encode("ascii")
    for material in _legacy_materials():
        try:
            return _fernet(material, "v1").decrypt(encoded).decode("utf-8")
        except (InvalidToken, ValueError, UnicodeError):
            continue
    raise SecretStoreError("legacy stored secret cannot be decrypted")


def _decrypt_v2(payload: str) -> str:
    kid, sep, token = payload.partition(":")
    if not sep or len(kid) != _KID_LENGTH or not token:
        raise SecretStoreError("malformed v2 encrypted secret")
    material = next((item for item in _v2_materials() if _kid(item) == kid), None)
    if material is None:
        raise SecretStoreError("encryption key id is not configured")
    try:
        return _fernet(material, "v2").decrypt(token.encode("ascii")).decode("utf-8")
    except (InvalidToken, ValueError, UnicodeError) as exc:
        raise SecretStoreError("stored secret cannot be decrypted") from exc


def decrypt_secret(value):
    """读取 v1/v2 密文；兼容旧明文。失败抛 SecretStoreError，绝不返回密文冒充明文。"""
    text = "" if value is None else str(value)
    if not text or not is_encrypted(text):
        return text
    if text.startswith(LEGACY_PREFIX):
        return _decrypt_legacy(text[len(LEGACY_PREFIX) :])
    return _decrypt_v2(text[len(PREFIX) :])


def rotate_secret(value):
    """把任意可读值重新加密为当前密钥下的 v2 密文；空值保持不变。"""
    text = "" if value is None else str(value)
    if not text:
        return text
    return encrypt_secret(decrypt_secret(text))
