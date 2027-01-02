#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Rust 独立运行版打包脚本：产物目录/文件名与 Python 版（deploy/standalone.py + standalone.yml）对齐，
用户把新包解压覆盖旧目录即可沿用原有 data/、secrets/ 与 .env，无需改配置。

用法（仓库根目录）：python rust/deploy/package.py [--skip-build]
产物：rust/dist/rustdesk-api-server/ 目录，以及 rust/dist/rustdesk-api-server-{版本}-{平台}-rust.{tar.gz|zip} 和 .sha256。
"""

import hashlib
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
RUST = ROOT / "rust"
DIST = RUST / "dist"
PKG_DIR = DIST / "rustdesk-api-server"


def version():
    text = (ROOT / "version.py").read_text(encoding="utf-8")
    match = re.search(r"APP_VERSION\s*=\s*['\"]([^'\"]+)['\"]", text)
    if not match:
        raise SystemExit("无法从 version.py 读取 APP_VERSION")
    return match.group(1).lstrip("v")


def artifact():
    machine = platform.machine().lower()
    if sys.platform.startswith("linux"):
        arch = "x86_64" if machine in ("x86_64", "amd64") else machine
        return f"linux-{arch}"
    if sys.platform == "win32":
        arch = "x64" if machine in ("amd64", "x86_64") else machine
        return f"windows-{arch}"
    if sys.platform == "darwin":
        arch = "arm64" if machine in ("arm64", "aarch64") else "x86_64"
        return f"macos-{arch}"
    raise SystemExit(f"不支持的平台：{sys.platform}/{machine}")


def build():
    cmd = ["cargo", "build", "--release", "--features", "standalone", "--locked"]
    print("+", " ".join(cmd))
    subprocess.run(cmd, cwd=str(RUST), check=True)


def assemble():
    exe_name = "rustdesk-api.exe" if os.name == "nt" else "rustdesk-api"
    built = RUST / "target" / "release" / exe_name
    if not built.exists():
        raise SystemExit(f"缺少可执行文件：{built}（先去掉 --skip-build 构建）")
    if PKG_DIR.exists():
        shutil.rmtree(PKG_DIR)
    PKG_DIR.mkdir(parents=True)
    # 可执行文件名与 Python 独立包一致，便于原地替换。
    target_exe = PKG_DIR / ("rustdesk-api-server.exe" if os.name == "nt" else "rustdesk-api-server")
    shutil.copy2(built, target_exe)
    shutil.copytree(ROOT / "static", PKG_DIR / "static")
    (PKG_DIR / "deploy").mkdir()
    shutil.copytree(ROOT / "deploy" / "web", PKG_DIR / "deploy" / "web")
    for name, src in (
        ("README-STANDALONE.md", ROOT / "deploy" / "README-STANDALONE.md"),
        (".env.example", ROOT / ".env.example"),
        ("LICENSE", ROOT / "LICENSE"),
    ):
        if src.exists():
            shutil.copy2(src, PKG_DIR / name)
    return target_exe


def archive(ver, art):
    suffix = "zip" if os.name == "nt" else "tar.gz"
    name = f"rustdesk-api-server-{ver}-{art}-rust.{suffix}"
    out = DIST / name
    if out.exists():
        out.unlink()
    if suffix == "zip":
        with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as zf:
            for path in sorted(PKG_DIR.rglob("*")):
                arc = Path(PKG_DIR.name) / path.relative_to(PKG_DIR)
                if path.is_dir():
                    zf.writestr(str(arc) + "/", "")
                else:
                    zf.write(path, str(arc))
    else:
        with tarfile.open(out, "w:gz") as tf:
            tf.add(PKG_DIR, arcname=PKG_DIR.name)
    digest = hashlib.sha256(out.read_bytes()).hexdigest()
    sha = DIST / (name + ".sha256")
    sha.write_text(f"{digest}  {name}\n", encoding="utf-8")
    return out, digest


def _force_utf8_streams():
    # Windows CI 控制台默认 cp1252，直接打印中文路径会抛 UnicodeEncodeError。
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except (AttributeError, ValueError):
            pass


def main():
    _force_utf8_streams()
    skip = "--skip-build" in sys.argv[1:]
    ver, art = version(), artifact()
    if not skip:
        build()
    exe = assemble()
    out, digest = archive(ver, art)
    print(f"可执行文件：{exe}")
    print(f"产物：{out}  ({out.stat().st_size} 字节)")
    print(f"SHA-256：{digest}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
