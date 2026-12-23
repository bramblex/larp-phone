#!/usr/bin/env python3
"""
Static validator for Vice Phone `app.json` manifests and `.lpa` ZIP packages.
Zero third-party dependencies (Python 3 stdlib only).

Usage:
  python validate_lpa.py path/to/my-app.lpa
  python validate_lpa.py path/to/app-dir/
  python validate_lpa.py path/to/app.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import posixpath
import re
import struct
import sys
import zipfile
from pathlib import Path
from typing import Any

MAX_LPA_BYTES = 256 * 1024 * 1024  # 256 MiB
CURRENT_PHONE_PROTOCOL = 1
SLUG_RE = re.compile(r"^[A-Za-z0-9_-]{1,64}$")
RESERVED_IDS = {".", "..", "music", "settings", "os", "manager"}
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
KNOWN_PATH_RUNTIMES = {"python", "python3", "py", "node", "bun", "deno", "uv", "java", "php", "ruby"}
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
    parts = [p for p in s.replace("\\", "/").split("/") if p]
    return ".." in parts


def parse_png_dimensions(data: bytes) -> tuple[int, int] | None:
    if len(data) < 24 or data[:8] != PNG_MAGIC or data[12:16] != b"IHDR":
        return None
    w, h = struct.unpack(">II", data[16:24])
    return (w, h)


def validate_manifest(
    mf: Any,
    rep: Report,
    *,
    file_exists_fn,
    dir_exists_fn,
    read_bytes_fn,
    strict_files: bool,
) -> None:
    if not isinstance(mf, dict):
        rep.error("app.json root must be a JSON object")
        return

    schema_ver = mf.get("schema_version", 1)
    if schema_ver != 1:
        rep.error(f"schema_version must be 1 (got {schema_ver!r})")

    min_proto = mf.get("min_phone_protocol", mf.get("min_hub_protocol", 1))
    if not isinstance(min_proto, int) or min_proto < 1 or min_proto > CURRENT_PHONE_PROTOCOL:
        rep.error(f"min_phone_protocol must be in 1..={CURRENT_PHONE_PROTOCOL} (got {min_proto!r})")

    app_id = str(mf.get("id", "")).strip()
    if not app_id:
        rep.error("id is required and cannot be empty")
    elif app_id in RESERVED_IDS:
        rep.error(f"id '{app_id}' is reserved and forbidden")
    elif not SLUG_RE.match(app_id):
        rep.error(f"id '{app_id}' must match ^[A-Za-z0-9_-]{{1,64}}$")
    else:
        rep.info(f"App ID: {app_id}")

    name = str(mf.get("name", "")).strip()
    if not name:
        rep.error("name is required and cannot be empty")

    runtime = str(mf.get("runtime", "webapp")).strip().lower()
    if runtime not in {"webapp", "native"}:
        rep.error(f"runtime must be 'webapp' (default) or 'native' (got {runtime!r})")
    else:
        rep.info(f"Runtime: {runtime}")

    accent = str(mf.get("accent", "#3b82f6")).strip()
    if accent and not HEX_COLOR_RE.match(accent):
        rep.warn(f"accent '{accent}' is not a standard #RRGGBB hex color")

    shm_name = str(mf.get("shm_name", "")).strip()
    if shm_name:
        rep.warn("shm_name is obsolete and ignored (all apps stream over LARP_PHONE_FRAME_PIPE LPH1/LPF1)")

    if runtime == "webapp":
        webapp = mf.get("webapp")
        if not isinstance(webapp, dict):
            rep.error("runtime='webapp' (default) requires a `webapp` object (for native apps, set runtime='native')")
        else:
            url = str(webapp.get("url", "")).strip()
            static_dir = str(webapp.get("static_dir", "")).strip()
            backend = webapp.get("backend")
            if not url and not static_dir and not isinstance(backend, dict):
                rep.error("webapp must specify at least one of `url`, `static_dir`, or `backend`")
            if static_dir:
                if is_unsafe_rel_path(static_dir):
                    rep.error(f"webapp.static_dir must be a safe relative path (got {static_dir!r})")
                elif strict_files and not dir_exists_fn(static_dir):
                    rep.error(f"webapp.static_dir not found inside package/dir: {static_dir}")
            for list_field in ("scripts", "styles"):
                items = webapp.get(list_field, [])
                if not isinstance(items, list) or not all(isinstance(x, str) for x in items):
                    rep.error(f"webapp.{list_field} must be a list of relative file paths")
                else:
                    for rel in items:
                        if is_unsafe_rel_path(rel):
                            rep.error(f"webapp.{list_field} contains unsafe path: {rel!r}")
                        elif strict_files and not file_exists_fn(rel):
                            rep.error(f"webapp.{list_field} file not found: {rel}")
            fps = webapp.get("fps", 30)
            if not isinstance(fps, int) or fps < 1 or fps > 60:
                rep.error(f"webapp.fps must be an integer in 1..=60 (got {fps!r})")
            if backend is not None:
                if not isinstance(backend, dict):
                    rep.error("webapp.backend must be an object")
                else:
                    bcmd = str(backend.get("cmd", "")).strip()
                    bcwd = str(backend.get("cwd", ".")).strip()
                    if not bcmd:
                        rep.error("webapp.backend.cmd is required when backend is declared")
                    elif bcmd.lower() not in KNOWN_PATH_RUNTIMES:
                        if is_unsafe_rel_path(bcmd):
                            rep.error(f"webapp.backend.cmd must be a safe relative path or PATH runtime (got {bcmd!r})")
                        elif strict_files and not file_exists_fn(bcmd):
                            rep.error(f"webapp.backend.cmd target not found inside package/dir: {bcmd}")
                    if bcwd and is_unsafe_rel_path(bcwd):
                        rep.error(f"webapp.backend.cwd must be a safe relative path (got {bcwd!r})")
                    bport = backend.get("port", 0)
                    if not isinstance(bport, int) or bport < 0 or bport > 65535:
                        rep.error(f"webapp.backend.port must be in 0..=65535 (got {bport!r})")
    else:
        entry = mf.get("entry")
        if not isinstance(entry, dict):
            rep.error("runtime='native' requires an `entry` object")
        else:
            cmd = str(entry.get("cmd", "")).strip()
            cwd = str(entry.get("cwd", ".")).strip()
            if not cmd:
                rep.error("entry.cmd is required for runtime='native'")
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
            entry_env = entry.get("env")
            if entry_env is not None:
                if not isinstance(entry_env, dict) or not all(
                    isinstance(k, str) and isinstance(v, str) for k, v in entry_env.items()
                ):
                    rep.error("entry.env must be a map of string keys to string values")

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
            dims = parse_png_dimensions(read_bytes_fn(icon))
            if dims is None:
                rep.error(f"icon '{icon}' is not a valid PNG file")
            else:
                rep.info(f"Icon '{icon}': {dims[0]}x{dims[1]} PNG")
                if dims[0] != dims[1] or dims[0] < 64 or dims[0] > 1024:
                    rep.warn(f"icon '{icon}' is {dims[0]}x{dims[1]} (recommended square PNG, 128x128..1024x1024)")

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
                rep.error(f"settings_schema[{idx}] ('{key}') invalid type '{ftype}'")
            if ftype == "select":
                opts = item.get("options")
                if not isinstance(opts, list) or len(opts) == 0 or not all(isinstance(o, str) for o in opts):
                    rep.error(f"settings_schema[{idx}] ('{key}') select requires non-empty string options[]")
                elif "default" in item and item["default"] not in opts:
                    rep.warn(f"settings_schema[{idx}] ('{key}') default {item['default']!r} not in options")


def validate_lpa_zip(path: Path, rep: Report, allow_no_license: bool) -> None:
    size = path.stat().st_size
    size_mb = size / (1024 * 1024)
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    rep.info(f"Archive: {path.name} ({size_mb:.2f} MiB)")
    rep.info(f"SHA-256: {digest}")
    if size > MAX_LPA_BYTES:
        rep.error(f"Archive exceeds 256 MiB upload limit ({size_mb:.2f} MiB)")

    try:
        zf = zipfile.ZipFile(path, "r")
    except zipfile.BadZipFile as exc:
        rep.error(f"Not a valid ZIP/.lpa archive: {exc}")
        return

    with zf:
        names = zf.namelist()
        manifest_entry: str | None = None
        strip_prefix = ""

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
                rep.warn(f"Runtime app data/ entry bundled in .lpa: {raw_name}")
            for p in parts:
                if p.lower() in SUSPICIOUS_BUNDLE_PARTS:
                    rep.warn(f"Suspicious user-data/secret entry bundled in .lpa: {raw_name}")
                    break
            if len(parts) == 1 and parts[0] == "app.json":
                manifest_entry = raw_name
                strip_prefix = ""
            elif len(parts) == 2 and parts[1] == "app.json" and manifest_entry is None:
                manifest_entry = raw_name
                strip_prefix = parts[0] + "/"

        if manifest_entry is None:
            rep.error("Missing app.json at archive root (or inside a single top-level directory)")
            return

        rel_map: dict[str, str] = {}
        dir_set: set[str] = set()
        for raw_name in names:
            norm = raw_name.replace("\\", "/")
            if strip_prefix:
                if not norm.startswith(strip_prefix):
                    continue
                rel = norm[len(strip_prefix) :]
            else:
                rel = norm
            rel = rel.lstrip("/")
            if not rel:
                continue
            if rel.endswith("/"):
                dir_set.add(rel.rstrip("/").lower())
            else:
                rel_map[rel.lower()] = raw_name
                parent = posixpath.dirname(rel)
                while parent and parent != ".":
                    dir_set.add(parent.lower())
                    parent = posixpath.dirname(parent)

        try:
            mf = json.loads(zf.read(manifest_entry).decode("utf-8-sig"))
        except Exception as exc:
            rep.error(f"Failed to parse {manifest_entry}: {exc}")
            return

        def lookup(rel_path: str) -> str | None:
            key = posixpath.normpath(rel_path.replace("\\", "/")).lstrip("./").lower()
            return rel_map.get(key)

        def dir_exists(rel_path: str) -> bool:
            key = posixpath.normpath(rel_path.replace("\\", "/")).strip("./").lower()
            return key in dir_set

        validate_manifest(
            mf,
            rep,
            file_exists_fn=lambda p: lookup(p) is not None,
            dir_exists_fn=dir_exists,
            read_bytes_fn=lambda p: zf.read(lookup(p)),  # type: ignore[arg-type]
            strict_files=True,
        )

        has_license = any(k == "license" or k.startswith("license.") or k == "copying" for k in rel_map)
        if not has_license:
            msg = "Missing LICENSE file at package root"
            if allow_no_license:
                rep.warn(msg)
            else:
                rep.error(msg)


def validate_directory(dir_path: Path, rep: Report, allow_no_license: bool) -> None:
    mf_path = dir_path / "app.json"
    if not mf_path.is_file():
        rep.error(f"app.json not found in {dir_path}")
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
        dir_exists_fn=lambda p: (dir_path / Path(p)).is_dir(),
        read_bytes_fn=lambda p: (dir_path / Path(p)).read_bytes(),
        strict_files=True,
    )
    has_license = any((dir_path / cand).is_file() for cand in ("LICENSE", "LICENSE.txt", "LICENSE.md", "COPYING"))
    if not has_license:
        rep.warn("Missing LICENSE file in app directory (required before packing .lpa)")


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
        dir_exists_fn=lambda p: (base / Path(p)).is_dir(),
        read_bytes_fn=lambda p: (base / Path(p)).read_bytes(),
        strict_files=False,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Validate Vice Phone app.json or .lpa package")
    parser.add_argument("target", help="Path to .lpa file, app directory, or app.json")
    parser.add_argument("--allow-no-license", action="store_true")
    args = parser.parse_args()

    target = Path(args.target)
    rep = Report()
    if not target.exists():
        print(f"ERROR: target not found: {target}", file=sys.stderr)
        return 2

    if target.is_dir():
        validate_directory(target, rep, args.allow_no_license)
    elif target.suffix.lower() in {".lpa", ".zip"}:
        validate_lpa_zip(target, rep, args.allow_no_license)
    elif target.name.lower() == "app.json" or target.suffix.lower() == ".json":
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
