# -*- coding: utf-8 -*-
"""第三方登录密钥与临时访问令牌的静态加密。

数据库只保存密文；密钥由 ``SECRET_KEY``（或显式配置的
``SECRET_ENCRYPTION_KEY``）派生，因此备份文件本身不包含可用的明文密钥。
旧版本遗留的明文值仍可读取，升级迁移会将其转换为密文。
"""

import base64
import hashlib

from cryptography.fernet import Fernet, InvalidToken
from django.conf import settings

PREFIX = "enc:v1:"


class SecretStoreError(Exception):
    """密文无法解密（通常是运行密钥被更换）。"""


def _fernet():
    material = getattr(settings, "SECRET_ENCRYPTION_KEY", "") or getattr(settings, "SECRET_KEY", "")
    if isinstance(material, bytes):
        material = material.decode("utf-8")
    if not material:
        raise SecretStoreError("secret storage key is not configured")
    digest = hashlib.sha256(("rustdesk-api:secret-store:v1:" + material).encode("utf-8")).digest()
    return Fernet(base64.urlsafe_b64encode(digest))


def is_encrypted(value):
    return isinstance(value, str) and value.startswith(PREFIX)


def encrypt_secret(value):
    """空值保持为空；已加密值不重复加密。"""
    text = "" if value is None else str(value)
    if not text or is_encrypted(text):
        return text
    token = _fernet().encrypt(text.encode("utf-8")).decode("ascii")
    return PREFIX + token


def decrypt_secret(value):
    """读取密文；兼容旧明文。无法解密时抛出 SecretStoreError，绝不返回密文冒充明文。"""
    text = "" if value is None else str(value)
    if not text or not is_encrypted(text):
        return text
    try:
        return _fernet().decrypt(text[len(PREFIX) :].encode("ascii")).decode("utf-8")
    except (InvalidToken, ValueError, UnicodeError) as exc:
        raise SecretStoreError("stored secret cannot be decrypted") from exc
