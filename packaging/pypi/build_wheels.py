#!/usr/bin/env python3
"""Build PEP 427 binary wheels for Seamlock from release tarballs.

Each wheel places the compiled `seamlock` binary in `seamlock-<ver>.data/scripts/seamlock`,
which pip, pipx, and uvx install directly onto PATH with zero Python wrapper overhead.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import pathlib
import stat
import tarfile
import zipfile

TARGETS = [
    ("aarch64-apple-darwin", "macosx_11_0_arm64", "seamlock", ".tar.gz"),
    ("x86_64-apple-darwin", "macosx_10_12_x86_64", "seamlock", ".tar.gz"),
    ("x86_64-unknown-linux-gnu", "manylinux_2_17_x86_64", "seamlock", ".tar.gz"),
    ("aarch64-unknown-linux-gnu", "manylinux_2_17_aarch64", "seamlock", ".tar.gz"),
    ("x86_64-pc-windows-msvc", "win_amd64", "seamlock.exe", ".zip"),
]


def record_entry(path: str, data: bytes) -> str:
    digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode("ascii")
    return f"{path},sha256={digest},{len(data)}"


def build_wheel(
    version: str,
    wheel_tag: str,
    bin_name: str,
    binary_bytes: bytes,
    readme_text: str,
    out_dir: pathlib.Path,
) -> pathlib.Path:
    dist_info = f"seamlock-{version}.dist-info"
    script_path = f"seamlock-{version}.data/scripts/{bin_name}"
    wheel_path = out_dir / f"seamlock-{version}-py3-none-{wheel_tag}.whl"

    metadata = (
        "Metadata-Version: 2.1\n"
        "Name: seamlock\n"
        f"Version: {version}\n"
        "Summary: Contract-level coherence and smart merging for parallel AI coding agents\n"
        "Home-page: https://github.com/lucas-rus/seamlock\n"
        "Author: Lucas-Michael Rus-Gheorghiu\n"
        "License: MIT OR Apache-2.0\n"
        "Project-URL: Homepage, https://github.com/lucas-rus/seamlock\n"
        "Project-URL: Repository, https://github.com/lucas-rus/seamlock\n"
        "Project-URL: Issues, https://github.com/lucas-rus/seamlock/issues\n"
        "Keywords: ai,agents,git,mcp,merge,parallel,coherence\n"
        "Classifier: Development Status :: 4 - Beta\n"
        "Classifier: Environment :: Console\n"
        "Classifier: Intended Audience :: Developers\n"
        "Classifier: License :: OSI Approved :: MIT License\n"
        "Classifier: License :: OSI Approved :: Apache Software License\n"
        "Classifier: Topic :: Software Development :: Version Control :: Git\n"
        "Description-Content-Type: text/markdown\n"
        "\n"
        f"{readme_text}"
    ).encode("utf-8")

    wheel_meta = (
        "Wheel-Version: 1.0\n"
        "Generator: seamlock-release\n"
        "Root-Is-Purelib: false\n"
        f"Tag: py3-none-{wheel_tag}\n"
    ).encode("utf-8")

    records: list[str] = []
    with zipfile.ZipFile(wheel_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zi = zipfile.ZipInfo(script_path)
        zi.create_system = 3  # Unix
        zi.external_attr = (stat.S_IFREG | 0o755) << 16
        zf.writestr(zi, binary_bytes)
        records.append(record_entry(script_path, binary_bytes))

        for rel, content in [
            (f"{dist_info}/METADATA", metadata),
            (f"{dist_info}/WHEEL", wheel_meta),
        ]:
            info = zipfile.ZipInfo(rel)
            info.create_system = 3
            info.external_attr = (stat.S_IFREG | 0o644) << 16
            zf.writestr(info, content)
            records.append(record_entry(rel, content))

        record_path = f"{dist_info}/RECORD"
        records.append(f"{record_path},,")
        record_bytes = ("\n".join(records) + "\n").encode("utf-8")
        info = zipfile.ZipInfo(record_path)
        info.create_system = 3
        info.external_attr = (stat.S_IFREG | 0o644) << 16
        zf.writestr(info, record_bytes)

    return wheel_path


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--version", required=True)
    parser.add_argument("--dist", type=pathlib.Path, default=pathlib.Path("dist"))
    parser.add_argument("--out", type=pathlib.Path, default=pathlib.Path("build/wheels"))
    parser.add_argument("--readme", type=pathlib.Path, default=pathlib.Path("README.md"))
    args = parser.parse_args()

    args.out.mkdir(parents=True, exist_ok=True)
    readme_text = args.readme.read_text(encoding="utf-8") if args.readme.exists() else ""

    for rust_target, wheel_tag, bin_name, ext in TARGETS:
        archive = args.dist / f"seamlock-v{args.version}-{rust_target}{ext}"
        if not archive.exists():
            raise FileNotFoundError(f"Missing release archive: {archive}")
        member_name = f"seamlock-v{args.version}-{rust_target}/{bin_name}"
        if ext == ".zip":
            with zipfile.ZipFile(archive, "r") as zf:
                binary_bytes = zf.read(member_name)
        else:
            with tarfile.open(archive, "r:gz") as tf:
                f = tf.extractfile(member_name)
                if f is None:
                    raise FileNotFoundError(f"Missing {member_name} inside {archive}")
                binary_bytes = f.read()
        whl = build_wheel(args.version, wheel_tag, bin_name, binary_bytes, readme_text, args.out)
        print(f"Built {whl}")


if __name__ == "__main__":
    main()
