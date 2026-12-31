#!/usr/bin/env python3
"""校验 vendor/ 下的本地补丁仍被实际使用且未被上游版本升级静默绕过。"""
from __future__ import annotations

import pathlib
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXPECTED_PATCHES = {
    "librqbit-dht": "9.1.0",
    "serde_with": "3.25.0",
}


def fail(msg: str) -> None:
    print(f"::error::{msg}", file=sys.stderr)
    raise SystemExit(1)


def load_toml(path: pathlib.Path) -> dict:
    try:
        with path.open("rb") as f:
            return tomllib.load(f)
    except Exception as exc:  # noqa: BLE001
        fail(f"无法解析 TOML {path}: {exc}")
        raise


def main() -> None:
    cargo = load_toml(ROOT / "Cargo.toml")
    patches = cargo.get("patch", {}).get("crates-io", {})
    for name, expected_version in EXPECTED_PATCHES.items():
        patch = patches.get(name)
        if not isinstance(patch, dict) or patch.get("path") != f"vendor/{name}":
            fail(f"Cargo.toml [patch.crates-io] 缺少 {name} -> vendor/{name} 路径补丁")

        manifest_path = ROOT / "vendor" / name / "Cargo.toml"
        manifest = load_toml(manifest_path)
        pkg = manifest.get("package", {})
        version = pkg.get("version")
        if version != expected_version:
            fail(
                f"vendor/{name} 版本变为 {version!r}（期望 {expected_version!r}）；"
                "上游升级后必须复审并更新补丁与 scripts/check_vendor_patches.py"
            )

        deps = manifest.get("dependencies", {})
        for dep_name in deps:
            if "chrono" in dep_name:
                fail(f"vendor/{name}/Cargo.toml 仍包含 chrono 依赖: {dep_name}")

        features = manifest.get("features", {})
        for feature_name in features:
            if "chrono" in feature_name:
                fail(f"vendor/{name}/Cargo.toml 仍包含悬空/未修复的 chrono feature: {feature_name}")

    lock_path = ROOT / "Cargo.lock"
    if not lock_path.is_file():
        fail("缺少 Cargo.lock（CI 应先生成临时 Cargo.lock 再运行本检查）")
    lock = load_toml(lock_path)
    packages = lock.get("package", [])

    for name, expected_version in EXPECTED_PATCHES.items():
        matches = [p for p in packages if p.get("name") == name]
        if len(matches) != 1:
            fail(f"Cargo.lock 中 {name} 解析数量为 {len(matches)}（期望 1，确保 path 补丁唯一生效）")
        pkg = matches[0]
        if pkg.get("version") != expected_version:
            fail(
                f"Cargo.lock 中 {name} 版本为 {pkg.get('version')!r}（期望 {expected_version!r}），"
                "补丁可能被上游新版本绕过"
            )
        if "source" in pkg:
            fail(
                f"Cargo.lock 中 {name} 来源为 {pkg.get('source')!r}，"
                "path 补丁未生效（可能被上游版本升级绕过）"
            )

    if any(p.get("name") == "chrono" for p in packages):
        fail("Cargo.lock 仍解析出 chrono 依赖（RUSTSEC-2026-0543 补丁失效）")

    print("✅ vendor 补丁校验通过：librqbit-dht=9.1.0、serde_with=3.25.0 均为本地 path，chrono 未进入依赖图")


if __name__ == "__main__":
    main()
