# -*- coding: utf-8 -*-
"""严格的 JSON 请求体解析（对齐 Rust 侧 serde_json 的判据）。

Python 的 ``json.loads`` 比 RFC 8259 宽松：接受 ``NaN`` / ``Infinity``、未配对的代理项
（例如 U+D800），也不限制嵌套深度；这些输入 serde_json 一律判为非法 JSON。两边
都把它们当非法处理可以保持双跑一致，同时避免代理项写进 SQLite 时抛 UnicodeEncodeError。
"""

import json
import math

_MAX_DEPTH = 128


def _reject_constant(name):
    raise ValueError("non-standard JSON constant: %s" % name)


def _parse_int(text):
    """整数字面量超出 f64 可表示范围时判为非法（serde_json 报 number out of range）。

    serde_json 会把装不进 i64/u64 的整数字面量降级成 f64（例如 400 位数字直接溢出报错），
    所以 Python 侧同样只在量级溢出 f64 时才判非法，其余大整数照常解析。
    """
    value = int(text)
    try:
        finite = math.isfinite(float(value))
    except OverflowError:
        finite = False
    if not finite:
        raise ValueError("integer out of range: %s" % text[:32])
    return value


def has_surrogate(value):
    """递归检查字符串里有没有未配对的代理项（UTF-16 转义残留）。"""
    stack = [value]
    while stack:
        node = stack.pop()
        if isinstance(node, str):
            if any(0xD800 <= ord(ch) <= 0xDFFF for ch in node):
                return True
        elif isinstance(node, dict):
            stack.extend(node.keys())
            stack.extend(node.values())
        elif isinstance(node, (list, tuple)):
            stack.extend(node)
    return False


def too_deep(value, limit=_MAX_DEPTH):
    """嵌套超过 ``limit`` 层视为非法（serde_json 有递归上限，默认 128）。"""
    stack = [(value, 1)]
    while stack:
        node, depth = stack.pop()
        if depth > limit:
            return True
        if isinstance(node, dict):
            stack.extend((v, depth + 1) for v in node.values())
        elif isinstance(node, (list, tuple)):
            stack.extend((v, depth + 1) for v in node)
    return False


def non_finite(value):
    """递归检查有没有 inf / nan（Python 把 1e999 解析成 inf，而 serde_json 直接报错）。"""
    stack = [value]
    while stack:
        node = stack.pop()
        if isinstance(node, float):
            if node != node or node in (float("inf"), float("-inf")):
                return True
        elif isinstance(node, dict):
            stack.extend(node.values())
        elif isinstance(node, (list, tuple)):
            stack.extend(node)
    return False


def py_int(value):
    """Python ``int(x)`` 的严格版本（bool/int/float/str）；其他类型或非法返回 None。"""
    if isinstance(value, bool):
        num = 1 if value else 0
    elif isinstance(value, int):
        num = value
    elif isinstance(value, float):
        if value != value or value in (float("inf"), float("-inf")):
            return None
        num = int(value)
    elif isinstance(value, str):
        try:
            num = int(value)
        except ValueError:
            return None
    else:
        return None
    return max(-(2**63), min(2**63 - 1, num))


def loads(raw):
    """解析 JSON 文本，返回 (值, 是否合法)；NaN/Infinity、越界整数、未配对代理项、过深嵌套均算非法。"""
    try:
        if isinstance(raw, (bytes, bytearray)):
            raw = raw.decode("utf-8")
        data = json.loads(raw or "{}", parse_constant=_reject_constant, parse_int=_parse_int)
    except (ValueError, TypeError, UnicodeDecodeError, RecursionError):
        return None, False
    if too_deep(data) or has_surrogate(data) or non_finite(data):
        return None, False
    return data, True


def parse_object(raw):
    """把请求体解析成 dict；非法、非对象、含非标准结构时返回 None。"""
    data, valid = loads(raw)
    if not valid or not isinstance(data, dict):
        return None
    return data


def as_text(value):
    """``(data.get(key) or "")`` 的文本形态（对齐 Rust 的 or_empty，避免非字符串输入 500）。"""
    if value is None:
        return ""
    if isinstance(value, str):
        return value
    if isinstance(value, bool):
        return "True" if value else ""
    if isinstance(value, (int, float)):
        return "" if value == 0 else str(value)
    if isinstance(value, (list, dict)):
        return json.dumps(value, ensure_ascii=False, separators=(",", ":")) if value else ""
    return ""
