#!/usr/bin/env python3
"""
Static validator for larp-phone-hub `plugin.json` manifests and `.lpp` ZIP packages.
Zero third-party dependencies (Python 3 stdlib only).

Usage:
  python validate_lpp.py path/to/my-plugin.lpp
  python validate_lpp.py path/to/plugin-dir/
  python validate_lpp.py path/to/plugin.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import posixpath
import re
import struct
import sys
import zipfile
from pathlib import Path
from typing import Any

MAX_LPP_BYTES = 256 * 1024 * 1024  # 256 MiB (matches phone-hub/src/server.rs)
CURRENT_HUB_PROTOCOL = 1
SLUG_RE = re.compile(r"^[A-Za-z0-9_-]{1,64}$")
HEX_COLOR_RE = re.compile(r"^#[0-9A-Fa-f]{6}$")
WIN_ABS_RE = re.compile(r"^[A-Za-z]:[/\\]|^\\\\")
VALID_SETTING_TYPES = {"string", "number", "bool", "select", "path", "secret"}
KNOWN_CAPABILITIES = {
    "autostart",
    "background_audio",
    "disable_hold_exit",
    "key_release",
    "notifications",
}
SUSPICIOUS_BUNDLE_PARTS = {
    "profiles",
    "ebwebview",
    "user data",
    "cookies",
    "cookies-journal",
    ".env",
}
PNG_MAGIC = b"\x89PNG\r\n\x1a\n"


class Report:
    def __init__(self) -> None:
        self.errors: list[str] = []
        self.warnings: list[str] = []
        self.infos: list[str] = []

    def error(self, msg: str) -> None:
        self.errors.append(msg)

    def warn(self, msg: str) -> None:
        self.warnings.append(msg)

    def info(self, msg: str) -> None:
        self.infos.append(msg)


def is_unsafe_rel_path(raw: str) -> bool:
    s = raw.strip()
    if not s:
        return False
    if WIN_ABS_RE.match(s) or s.startswith("/") or s.startswith("\\"):
        return True
    norm = s.replace("\\", "/")
    parts = [p for p in norm.split("/") if p]
    return ".." in parts


def parse_png_dimensions(data: bytes) -> tuple[int, int] | None:
    if len(data) < 24 or data[:8] != PNG_MAGIC:
        return None
    if data[12:16] != b"IHDR":
        return None
    w, h = struct.unpack(">II", data[16:24])
    return (w, h)


def validate_manifest(
    mf: Any,
    rep: Report,
    *,
    file_exists_fn,
    read_bytes_fn,
    strict_files: bool,
) -> None:
    if not isinstance(mf, dict):
        rep.error("plugin.json root must be a JSON object")
        return

    schema_ver = mf.get("schema_version", 1)
    if schema_ver != 1:
        rep.error(f"schema_version must be 1 (got {schema_ver!r})")

    min_proto = mf.get("min_hub_protocol", 1)
    if not isinstance(min_proto, int) or min_proto < 1 or min_proto > CURRENT_HUB_PROTOCOL:
        rep.error(
            f"min_hub_protocol must be an integer in 1..={CURRENT_HUB_PROTOCOL} (got {min_proto!r})"
        )

    plugin_id = str(mf.get("id", "")).strip()
    if not plugin_id:
        rep.error("id is required and cannot be empty")
    elif plugin_id in {".", "..", "music"}:
        rep.error(f"id '{plugin_id}' is reserved and forbidden")
    elif not SLUG_RE.match(plugin_id):
        rep.error(f"id '{plugin_id}' must match ^[A-Za-z0-9_-]{{1,64}}$")
    else:
        rep.info(f"Plugin ID: {plugin_id}")

    name = str(mf.get("name", "")).strip()
    if not name:
        rep.error("name is required and cannot be empty")

    accent = str(mf.get("accent", "#3b82f6")).strip()
    if accent and not HEX_COLOR_RE.match(accent):
        rep.warn(f"accent '{accent}' is not a standard #RRGGBB hex color")

    shm_name = str(mf.get("shm_name", "")).strip()
    if shm_name:
        if shm_name.lower() == r"local\larpphonestreamfb":
            rep.error("shm_name MUST NOT be Local\\LarpPhoneStreamFB (owned exclusively by Phone Hub)")
        elif not shm_name.startswith(r"Local\LarpPhoneApp_"):
            rep.warn(f"shm_name '{shm_name}' does not follow convention Local\\LarpPhoneApp_<id>")

    # Entry spec
    entry = mf.get("entry")
    if not isinstance(entry, dict):
        rep.error("entry object is required")
    else:
        cmd = str(entry.get("cmd", "")).strip()
        cwd = str(entry.get("cwd", ".")).strip()
        if not cmd:
            rep.error("entry.cmd is required")
        elif is_unsafe_rel_path(cmd):
            rep.error(f"entry.cmd must be a safe relative path (got {cmd!r})")
        elif strict_files and not file_exists_fn(cmd):
            rep.error(f"entry.cmd target not found inside package/dir: {cmd}")

        if cwd and is_unsafe_rel_path(cwd):
            rep.error(f"entry.cwd must be a safe relative path (got {cwd!r})")

        for field_name in ("args", "login_args"):
            val = entry.get(field_name)
            if val is not None:
                if not isinstance(val, list) or not all(isinstance(x, str) for x in val):
                    rep.error(f"entry.{field_name} must be a list of strings")

    # Icon
    icon = str(mf.get("icon", "")).strip()
    if not icon:
        rep.warn("icon is empty (recommended: 128x128 transparent icon.png)")
    elif is_unsafe_rel_path(icon):
        rep.error(f"icon must be a relative path (got {icon!r})")
    elif strict_files:
        if not file_exists_fn(icon):
            rep.error(f"icon file not found: {icon}")
        else:
            raw_icon = read_bytes_fn(icon)
            dims = parse_png_dimensions(raw_icon)
            if dims is None:
                rep.error(f"icon '{icon}' is not a valid PNG file")
            else:
                rep.info(f"Icon '{icon}': {dims[0]}x{dims[1]} PNG")
                if dims[0] != dims[1] or dims[0] < 64 or dims[0] > 1024:
                    rep.warn(
                        f"icon '{icon}' is {dims[0]}x{dims[1]} (recommended square PNG, 128x128 to 512x512)"
                    )

    # Capabilities
    caps = mf.get("capabilities", {})
    if not isinstance(caps, dict):
        rep.error("capabilities must be an object")
    else:
        for k, v in caps.items():
            if k not in KNOWN_CAPABILITIES:
                rep.warn(f"unknown capability key: '{k}'")
            if not isinstance(v, bool):
                rep.error(f"capabilities.{k} must be a boolean")

    # settings_schema
    schema = mf.get("settings_schema", [])
    if not isinstance(schema, list):
        rep.error("settings_schema must be an array")
    else:
        seen_keys: set[str] = set()
        for idx, item in enumerate(schema):
            if not isinstance(item, dict):
                rep.error(f"settings_schema[{idx}] must be an object")
                continue
            key = str(item.get("key", "")).strip()
            label = str(item.get("label", "")).strip()
            ftype = str(item.get("type", "string")).strip()
            if not key:
                rep.error(f"settings_schema[{idx}].key is required")
            elif key in seen_keys:
                rep.error(f"duplicate settings_schema key: '{key}'")
            else:
                seen_keys.add(key)
            if not label:
                rep.error(f"settings_schema[{idx}] ('{key}') missing label")
            if ftype not in VALID_SETTING_TYPES:
                rep.error(
                    f"settings_schema[{idx}] ('{key}') invalid type '{ftype}' "
                    f"(allowed: {', '.join(sorted(VALID_SETTING_TYPES))})"
                )
            if ftype == "select":
                opts = item.get("options")
                if not isinstance(opts, list) or len(opts) == 0 or not all(isinstance(o, str) for o in opts):
                    rep.error(f"settings_schema[{idx}] ('{key}') select field requires non-empty string options[]")
                elif "default" in item and item["default"] not in opts:
                    rep.warn(f"settings_schema[{idx}] ('{key}') default {item['default']!r} not in options")
            if ftype == "number":
                mn = item.get("min")
                mx = item.get("max")
                if mn is not None and mx is not None and isinstance(mn, (int, float)) and isinstance(mx, (int, float)):
                    if mn > mx:
                        rep.error(f"settings_schema[{idx}] ('{key}') min ({mn}) > max ({mx})")


def validate_lpp_zip(path: Path, rep: Report, allow_no_license: bool) -> None:
    size = path.stat().st_size
    size_mb = size / (1024 * 1024)
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    rep.info(f"Archive: {path.name} ({size_mb:.2f} MiB)")
    rep.info(f"SHA-256: {digest}")
    if size > MAX_LPP_BYTES:
        rep.error(f"Archive exceeds 256 MiB WebUI upload limit ({size_mb:.2f} MiB)")

    try:
        zf = zipfile.ZipFile(path, "r")
    except zipfile.BadZipFile as exc:
        rep.error(f"Not a valid ZIP/.lpp archive: {exc}")
        return

    with zf:
        names = zf.namelist()
        manifest_entry: str | None = None
        strip_prefix = ""

        # Check Zip-Slip and locate plugin.json (root or single top-level dir)
        for raw_name in names:
            norm = raw_name.replace("\\", "/")
            if norm.startswith("/") or WIN_ABS_RE.match(raw_name):
                rep.error(f"Dangerous absolute archive path: {raw_name}")
                continue
            parts = [p for p in norm.split("/") if p]
            if ".." in parts:
                rep.error(f"Dangerous Zip-Slip path: {raw_name}")
                continue
            if len(parts) >= 2 and parts[0].lower() == "data":
                rep.warn(f"Runtime plugin data/ entry bundled in .lpp: {raw_name}")
            for p in parts:
                if p.lower() in SUSPICIOUS_BUNDLE_PARTS:
                    rep.warn(f"Suspicious user-data/secret entry bundled in .lpp: {raw_name}")
                    break
            if len(parts) == 1 and parts[0] == "plugin.json":
                manifest_entry = raw_name
                strip_prefix = ""
            elif len(parts) == 2 and parts[1] == "plugin.json" and manifest_entry is None:
                manifest_entry = raw_name
                strip_prefix = parts[0] + "/"

        if manifest_entry is None:
            rep.error("Missing plugin.json at archive root (or inside a single top-level directory)")
            return

        # Build normalized lookup table after stripping prefix
        rel_map: dict[str, str] = {}
        for raw_name in names:
            norm = raw_name.replace("\\", "/")
            if strip_prefix:
                if not norm.startswith(strip_prefix):
                    continue
                rel = norm[len(strip_prefix) :]
            else:
                rel = norm
            rel = rel.lstrip("/")
            if rel and not rel.endswith("/"):
                rel_map[rel.lower()] = raw_name

        try:
            mf = json.loads(zf.read(manifest_entry).decode("utf-8-sig"))
        except Exception as exc:
            rep.error(f"Failed to parse {manifest_entry}: {exc}")
            return

        def lookup(rel_path: str) -> str | None:
            key = posixpath.normpath(rel_path.replace("\\", "/")).lstrip("./").lower()
            return rel_map.get(key)

        validate_manifest(
            mf,
            rep,
            file_exists_fn=lambda p: lookup(p) is not None,
            read_bytes_fn=lambda p: zf.read(lookup(p)),  # type: ignore[arg-type]
            strict_files=True,
        )

        has_license = any(
            k == "license" or k.startswith("license.") or k == "copying"
            for k in rel_map
        )
        if not has_license:
            msg = "Missing LICENSE file at package root"
            if allow_no_license:
                rep.warn(msg)
            else:
                rep.error(msg)


def validate_directory(dir_path: Path, rep: Report, allow_no_license: bool) -> None:
    mf_path = dir_path / "plugin.json"
    if not mf_path.is_file():
        rep.error(f"plugin.json not found in {dir_path}")
        return
    try:
        mf = json.loads(mf_path.read_text(encoding="utf-8-sig"))
    except Exception as exc:
        rep.error(f"Failed to parse {mf_path}: {exc}")
        return

    validate_manifest(
        mf,
        rep,
        file_exists_fn=lambda p: (dir_path / Path(p)).is_file(),
        read_bytes_fn=lambda p: (dir_path / Path(p)).read_bytes(),
        strict_files=True,
    )
    has_license = any(
        (dir_path / cand).is_file() for cand in ("LICENSE", "LICENSE.txt", "LICENSE.md", "COPYING")
    )
    if not has_license:
        msg = "Missing LICENSE file in plugin directory"
        if allow_no_license:
            rep.warn(msg)
        else:
            rep.warn(msg + " (required before packing .lpp)")


def validate_manifest_file(mf_path: Path, rep: Report) -> None:
    try:
        mf = json.loads(mf_path.read_text(encoding="utf-8-sig"))
    except Exception as exc:
        rep.error(f"Failed to parse {mf_path}: {exc}")
        return
    base = mf_path.parent
    validate_manifest(
        mf,
        rep,
        file_exists_fn=lambda p: (base / Path(p)).is_file(),
        read_bytes_fn=lambda p: (base / Path(p)).read_bytes(),
        strict_files=False,
    )


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Validate larp-phone-hub plugin.json or .lpp package"
    )
    parser.add_argument("target", help="Path to .lpp file, plugin directory, or plugin.json")
    parser.add_argument(
        "--allow-no-license",
        action="store_true",
        help="Downgrade missing LICENSE in .lpp from error to warning",
    )
    args = parser.parse_args()

    target = Path(args.target)
    rep = Report()

    if not target.exists():
        print(f"ERROR: target not found: {target}", file=sys.stderr)
        return 2

    if target.is_dir():
        validate_directory(target, rep, args.allow_no_license)
    elif target.suffix.lower() in {".lpp", ".zip"}:
        validate_lpp_zip(target, rep, args.allow_no_license)
    elif target.name.lower() == "plugin.json" or target.suffix.lower() == ".json":
        validate_manifest_file(target, rep)
    else:
        rep.error(f"Unsupported target type: {target}")

    for line in rep.infos:
        print(f"[INFO] {line}")
    for line in rep.warnings:
        print(f"[WARN] {line}")
    for line in rep.errors:
        print(f"[FAIL] {line}")

    if rep.errors:
        print(f"\nRESULT: FAILED ({len(rep.errors)} error(s), {len(rep.warnings)} warning(s))")
        return 1
    print(f"\nRESULT: PASSED (0 errors, {len(rep.warnings)} warning(s))")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
