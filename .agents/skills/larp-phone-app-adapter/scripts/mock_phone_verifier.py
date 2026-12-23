#!/usr/bin/env python3
"""
Zero-GTA6 end-to-end Dual Named Pipe verifier for Vice Phone Apps (WebApp & Native).
Pure Python 3 stdlib (zero external packages required).

Verifies BOTH channels cleanly isolated:
  - Control Plane: Duplex Named Pipe (`LARP_PHONE_CTRL_PIPE`, NDJSON: hello/welcome/ping/input/lifecycle/exit)
  - Video Plane  : Unidirectional Named Pipe (`LARP_PHONE_FRAME_PIPE`, LPH1 + LPF1 512x1024 frames)

Supports BOTH:
  - Default `runtime: "webapp"` apps (spawns `larp-phone.exe webapp-host --manifest <app.json> --mode phone`)
  - Explicit `runtime: "native"` apps (spawns `entry.cmd` + `entry.args`)

Usage:
  python mock_phone_verifier.py --manifest path/to/app.json --dump-png preview.png
  python mock_phone_verifier.py --wait-only --dump-png preview.png
"""

from __future__ import annotations

import argparse
import ctypes
import json
import mmap
import os
import struct
import subprocess
import tempfile
import threading
import time
import zlib
from pathlib import Path
from typing import Any

LPS1_HEADER_SIZE = 64
LPS1_HEADER_FMT = "<4sIIIIIQQIIII8s"
FLAG_FLIP_Y = 1 << 1
FLAG_TRIPLE_BUFFER = 1 << 5
TRIPLE_BUFFER_SLOTS = 3

LPF1_FORMAT_RGBA8 = 0
LPF1_FORMAT_BGRA8 = 1
LPF1_FLAG_FLIP_Y = 1 << 0

# Win32 Named Pipe constants
PIPE_ACCESS_INBOUND = 0x00000001
PIPE_ACCESS_DUPLEX = 0x00000003
PIPE_TYPE_BYTE = 0x00000000
PIPE_READMODE_BYTE = 0x00000000
PIPE_WAIT = 0x00000000
PIPE_UNLIMITED_INSTANCES = 255
ERROR_PIPE_CONNECTED = 535
INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value


def write_png_rgb(path: Path, width: int, height: int, rgb_bytes: bytes) -> None:
    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    stride = width * 3
    raw_rows = bytearray()
    for y in range(height):
        raw_rows.append(0)
        row_start = y * stride
        raw_rows.extend(rgb_bytes[row_start : row_start + stride])

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw_rows), level=6))
        + chunk(b"IEND", b"")
    )
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(png)


def pixels_to_rgb(pixels: bytes, width: int, height: int, fmt: int, flip_y: bool) -> bytes:
    stride = width * 4
    rgb = bytearray(width * height * 3)
    dst_i = 0
    for y in range(height):
        src_y = (height - 1 - y) if flip_y else y
        base = src_y * stride
        if fmt == LPF1_FORMAT_BGRA8:
            for x in range(width):
                p = base + x * 4
                rgb[dst_i] = pixels[p + 2]
                rgb[dst_i + 1] = pixels[p + 1]
                rgb[dst_i + 2] = pixels[p]
                dst_i += 3
        else:
            for x in range(width):
                p = base + x * 4
                rgb[dst_i] = pixels[p]
                rgb[dst_i + 1] = pixels[p + 1]
                rgb[dst_i + 2] = pixels[p + 2]
                dst_i += 3
    return bytes(rgb)


def read_lps1_header(shm_name: str) -> dict[str, Any] | None:
    try:
        mm = mmap.mmap(-1, LPS1_HEADER_SIZE, tagname=shm_name, access=mmap.ACCESS_READ)
    except OSError:
        return None
    try:
        magic, ver, w, h, pix_fmt, stride, seq, hb_ms, flags, slot_stride, latest_slot, reading_slot, _ = struct.unpack(
            LPS1_HEADER_FMT, mm[0:LPS1_HEADER_SIZE]
        )
        if magic != b"LPS1" or ver != 1:
            return None
        return {
            "width": w,
            "height": h,
            "pixel_format": pix_fmt,
            "stride": stride,
            "frame_seq": seq,
            "heartbeat_ms": hb_ms,
            "flags": flags,
            "slot_stride": slot_stride,
            "latest_slot": latest_slot,
            "reading_slot": reading_slot,
        }
    finally:
        mm.close()


def read_lps1_frame_rgb(shm_name: str, width: int, height: int) -> tuple[dict[str, Any], bytes] | None:
    hdr = read_lps1_header(shm_name)
    if hdr is None or hdr["frame_seq"] == 0:
        return None
    w, h, pix_fmt = hdr["width"], hdr["height"], hdr["pixel_format"]
    stride = hdr["stride"] or (width * 4)
    flags = hdr["flags"]
    if w != width or h != height or pix_fmt not in (0, 1):
        return None
    frame_bytes = stride * height
    is_triple = (flags & FLAG_TRIPLE_BUFFER) != 0
    if is_triple:
        slot_stride = hdr["slot_stride"]
        if slot_stride < frame_bytes:
            return None
        total = LPS1_HEADER_SIZE + slot_stride * TRIPLE_BUFFER_SLOTS
        mm = mmap.mmap(-1, total, tagname=shm_name, access=mmap.ACCESS_READ)
        try:
            seq = struct.unpack("<Q", mm[24:32])[0]
            slot = struct.unpack("<I", mm[48:52])[0]
            if seq == 0 or slot >= TRIPLE_BUFFER_SLOTS:
                return None
            off = LPS1_HEADER_SIZE + slot * slot_stride
            pixels = mm[off : off + frame_bytes]
        finally:
            mm.close()
    else:
        mm = mmap.mmap(-1, LPS1_HEADER_SIZE + frame_bytes, tagname=shm_name, access=mmap.ACCESS_READ)
        try:
            seq = struct.unpack("<Q", mm[24:32])[0]
            if seq == 0:
                return None
            pixels = mm[LPS1_HEADER_SIZE : LPS1_HEADER_SIZE + frame_bytes]
        finally:
            mm.close()
    fmt = LPF1_FORMAT_BGRA8 if pix_fmt == 1 else LPF1_FORMAT_RGBA8
    return hdr, pixels_to_rgb(pixels, width, height, fmt, (flags & FLAG_FLIP_Y) != 0)


def _bind_kernel32() -> ctypes.WinDLL:
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.CreateNamedPipeW.argtypes = [
        ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_uint32,
        ctypes.c_uint32, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p,
    ]
    k32.CreateNamedPipeW.restype = ctypes.c_void_p
    k32.ConnectNamedPipe.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
    k32.ConnectNamedPipe.restype = ctypes.c_int
    k32.PeekNamedPipe.argtypes = [
        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32,
        ctypes.POINTER(ctypes.c_uint32), ctypes.POINTER(ctypes.c_uint32), ctypes.POINTER(ctypes.c_uint32),
    ]
    k32.PeekNamedPipe.restype = ctypes.c_int
    k32.ReadFile.argtypes = [
        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32,
        ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p,
    ]
    k32.ReadFile.restype = ctypes.c_int
    k32.WriteFile.argtypes = [
        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32,
        ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p,
    ]
    k32.WriteFile.restype = ctypes.c_int
    k32.FlushFileBuffers.argtypes = [ctypes.c_void_p]
    k32.FlushFileBuffers.restype = ctypes.c_int
    k32.CloseHandle.argtypes = [ctypes.c_void_p]
    k32.DisconnectNamedPipe.argtypes = [ctypes.c_void_p]
    return k32


class MockCtrlPipeConn:
    """Single-threaded non-deadlocking duplex NDJSON Named Pipe connection."""

    def __init__(self, k32: ctypes.WinDLL, handle: int) -> None:
        self._k32 = k32
        self._handle = handle
        self._buf = bytearray()
        self._closed = False

    def send_json(self, obj: dict[str, Any]) -> None:
        if self._closed:
            raise ConnectionError("Control pipe closed")
        raw = (json.dumps(obj, ensure_ascii=False) + "\n").encode("utf-8")
        written = ctypes.c_uint32(0)
        ok = self._k32.WriteFile(ctypes.c_void_p(self._handle), raw, len(raw), ctypes.byref(written), None)
        if not ok or written.value != len(raw):
            raise ConnectionError(f"WriteFile failed on ctrl pipe: err={ctypes.get_last_error()}")
        self._k32.FlushFileBuffers(ctypes.c_void_p(self._handle))

    def recv_json(self, timeout: float = 2.0) -> dict[str, Any] | None:
        deadline = time.monotonic() + timeout
        while True:
            nl = self._buf.find(b"\n")
            if nl != -1:
                line = bytes(self._buf[:nl]).decode("utf-8", errors="replace").strip()
                del self._buf[: nl + 1]
                if line:
                    return json.loads(line)
                continue
            if self._closed:
                raise ConnectionError("Control pipe closed")
            avail = ctypes.c_uint32(0)
            ok = self._k32.PeekNamedPipe(
                ctypes.c_void_p(self._handle), None, 0, None, ctypes.byref(avail), None
            )
            if not ok:
                raise ConnectionError(f"Control pipe peer disconnected: err={ctypes.get_last_error()}")
            if avail.value > 0:
                to_read = min(avail.value, 65536)
                chunk = ctypes.create_string_buffer(to_read)
                got = ctypes.c_uint32(0)
                rok = self._k32.ReadFile(
                    ctypes.c_void_p(self._handle), chunk, to_read, ctypes.byref(got), None
                )
                if not rok or got.value == 0:
                    raise ConnectionError("Control pipe EOF")
                self._buf.extend(chunk.raw[: got.value])
                continue
            if time.monotonic() >= deadline:
                return None
            time.sleep(0.005)

    def close(self) -> None:
        if not self._closed:
            self._closed = True
            self._k32.DisconnectNamedPipe(ctypes.c_void_p(self._handle))
            self._k32.CloseHandle(ctypes.c_void_p(self._handle))


class MockCtrlPipeServer:
    """Pure-stdlib Windows duplex Named Pipe server speaking NDJSON."""

    def __init__(self, pipe_name: str) -> None:
        self.pipe_name = pipe_name
        self._k32 = _bind_kernel32()
        self._connected_handle: int | None = None
        self._connected_ev = threading.Event()
        self._stop = threading.Event()
        self._handle = self._k32.CreateNamedPipeW(
            pipe_name,
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            None,
        )
        if not self._handle or self._handle == INVALID_HANDLE_VALUE:
            raise OSError(f"CreateNamedPipeW(ctrl) failed: err={ctypes.get_last_error()}")
        self._handle = int(self._handle)
        self._thread = threading.Thread(target=self._wait_connect, daemon=True)
        self._thread.start()

    def _wait_connect(self) -> None:
        ok = self._k32.ConnectNamedPipe(ctypes.c_void_p(self._handle), None)
        err = ctypes.get_last_error()
        if (ok or err == ERROR_PIPE_CONNECTED) and not self._stop.is_set():
            self._connected_handle = self._handle
            self._connected_ev.set()

    def accept(self, timeout: float) -> MockCtrlPipeConn | None:
        if not self._connected_ev.wait(timeout):
            return None
        assert self._connected_handle is not None
        h = self._connected_handle
        self._handle = 0
        return MockCtrlPipeConn(self._k32, h)

    def close(self) -> None:
        self._stop.set()
        if self._handle:
            try:
                with open(self.pipe_name, "r+b", buffering=0):
                    pass
            except OSError:
                pass
            try:
                self._k32.CloseHandle(ctypes.c_void_p(self._handle))
            except Exception:
                pass
            self._handle = 0


class MockFramePipeServer:
    """Pure-stdlib Windows Named Pipe server speaking LPH1 + LPF1."""

    def __init__(self, pipe_name: str) -> None:
        self.pipe_name = pipe_name
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self.handshake_app_id: str | None = None
        self.frame_count = 0
        self.latest_frame: tuple[dict[str, Any], bytes] | None = None
        self.latest_non_blank: tuple[dict[str, Any], bytes] | None = None
        self.last_frame_time = 0.0
        self._k32 = _bind_kernel32()
        self._thread = threading.Thread(target=self._accept_loop, daemon=True)
        self._thread.start()

    def _create_instance(self) -> int:
        h = self._k32.CreateNamedPipeW(
            self.pipe_name,
            PIPE_ACCESS_INBOUND,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            0,
            4 * 1024 * 1024,
            0,
            None,
        )
        if not h or h == INVALID_HANDLE_VALUE:
            raise OSError(f"CreateNamedPipeW(frame) failed: err={ctypes.get_last_error()}")
        return int(h)

    def _read_exact(self, handle: int, n: int) -> bytes | None:
        buf = bytearray(n)
        mv = memoryview(buf)
        got = 0
        read_n = ctypes.c_uint32(0)
        while got < n and not self._stop.is_set():
            chunk_ptr = (ctypes.c_char * (n - got)).from_buffer(mv[got:])
            ok = self._k32.ReadFile(ctypes.c_void_p(handle), chunk_ptr, n - got, ctypes.byref(read_n), None)
            if not ok or read_n.value == 0:
                return None
            got += read_n.value
        return bytes(buf) if got == n else None

    def _accept_loop(self) -> None:
        while not self._stop.is_set():
            try:
                h = self._create_instance()
            except OSError:
                return
            ok = self._k32.ConnectNamedPipe(ctypes.c_void_p(h), None)
            err = ctypes.get_last_error()
            if not ok and err != ERROR_PIPE_CONNECTED:
                self._k32.CloseHandle(ctypes.c_void_p(h))
                continue
            if self._stop.is_set():
                self._k32.CloseHandle(ctypes.c_void_p(h))
                return
            threading.Thread(target=self._client_loop, args=(h,), daemon=True).start()

    def _client_loop(self, handle: int) -> None:
        try:
            hs_hdr = self._read_exact(handle, 8)
            if not hs_hdr or hs_hdr[:4] != b"LPH1":
                return
            ver, _flags, id_len = struct.unpack_from("<BBH", hs_hdr, 4)
            if ver != 1 or id_len == 0 or id_len > 128:
                return
            id_bytes = self._read_exact(handle, id_len)
            if not id_bytes:
                return
            app_id = id_bytes.decode("utf-8", errors="replace")
            with self._lock:
                self.handshake_app_id = app_id

            while not self._stop.is_set():
                hdr_raw = self._read_exact(handle, 16)
                if not hdr_raw or hdr_raw[:4] != b"LPF1":
                    return
                w, h, fmt, fflags, _res, length = struct.unpack_from("<HHBBHI", hdr_raw, 4)
                if w == 0 or h == 0 or fmt > 1 or length != w * h * 4:
                    return
                pixels = self._read_exact(handle, length)
                if not pixels:
                    return
                rgb = pixels_to_rgb(pixels, w, h, fmt, (fflags & LPF1_FLAG_FLIP_Y) != 0)
                meta = {
                    "app_id": app_id,
                    "width": w,
                    "height": h,
                    "format": fmt,
                    "flags": fflags,
                    "len": length,
                }
                non_blank = len(set(rgb[::291])) > 3
                with self._lock:
                    self.frame_count += 1
                    self.last_frame_time = time.monotonic()
                    self.latest_frame = (meta, rgb)
                    if non_blank:
                        self.latest_non_blank = (meta, rgb)
        finally:
            self._k32.DisconnectNamedPipe(ctypes.c_void_p(handle))
            self._k32.CloseHandle(ctypes.c_void_p(handle))

    def snapshot(self) -> tuple[str | None, int, float, tuple[dict[str, Any], bytes] | None, tuple[dict[str, Any], bytes] | None]:
        with self._lock:
            return (
                self.handshake_app_id,
                self.frame_count,
                self.last_frame_time,
                self.latest_frame,
                self.latest_non_blank,
            )

    def close(self) -> None:
        self._stop.set()
        try:
            with open(self.pipe_name, "wb") as f:
                f.write(b"")
        except OSError:
            pass


def default_settings_from_manifest(mf: dict[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for field in mf.get("settings_schema", []):
        if isinstance(field, dict) and "key" in field and field.get("default") is not None:
            out[str(field["key"])] = field["default"]
    return out


def find_larp_phone_exe(override: str | None) -> Path | None:
    if override:
        p = Path(override)
        return p if p.is_file() else None
    script_root = Path(__file__).resolve()
    for p in script_root.parents:
        for cand in (p / "target" / "release" / "larp-phone.exe", p / "target" / "debug" / "larp-phone.exe"):
            if cand.is_file():
                return cand
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description="Mock Vice Phone Dual Named Pipe verifier (Ctrl NDJSON + LPH1/LPF1)")
    parser.add_argument("--manifest", help="Path to app.json (spawns WebApp host or native app automatically)")
    parser.add_argument("--phone-exe", help="Path to larp-phone.exe (auto-detected for webapp runtime)")
    parser.add_argument("--wait-only", action="store_true", help="Do not spawn; wait for app to connect")
    parser.add_argument("--ctrl-pipe", help="Override Control Named Pipe path")
    parser.add_argument("--pipe-name", help="Override Frame Named Pipe path")
    parser.add_argument("--timeout", type=float, default=18.0)
    parser.add_argument("--dump-png", help="Save captured 512x1024 LPF1 frame to this PNG path")
    parser.add_argument("--keys", default="down,up,confirm", help="Comma-separated logical keys to send")
    parser.add_argument("--test-exit", action="store_true")
    args = parser.parse_args()

    if not args.manifest and not args.wait_only:
        parser.error("Provide --manifest <app.json> or --wait-only")

    width, height = 512, 1024
    ctrl_pipe = args.ctrl_pipe or (
        r"\\.\pipe\LarpPhoneCtrl" if args.wait_only else rf"\\.\pipe\LarpPhoneCtrl_Mock_{os.getpid()}"
    )
    frame_pipe = args.pipe_name or (
        r"\\.\pipe\LarpPhoneFrame" if args.wait_only else rf"\\.\pipe\LarpPhoneFrame_Mock_{os.getpid()}"
    )

    ctrl_srv = MockCtrlPipeServer(ctrl_pipe)
    frame_srv = MockFramePipeServer(frame_pipe)
    print(f"[INFO] Mock Vice Phone ready | Ctrl Pipe: {ctrl_pipe} | Frame Pipe: {frame_pipe}")

    child: subprocess.Popen[bytes] | None = None
    tmp_dir: tempfile.TemporaryDirectory[str] | None = None
    mf: dict[str, Any] = {}
    results: list[tuple[str, bool, str]] = []

    def record(name: str, ok: bool, detail: str) -> None:
        results.append((name, ok, detail))
        print(f"[{'PASS' if ok else 'FAIL'}] {name}: {detail}")

    try:
        if args.manifest:
            mf_path = Path(args.manifest).resolve()
            mf = json.loads(mf_path.read_text(encoding="utf-8-sig"))
            expected_app_id = str(mf["id"])
            runtime = str(mf.get("runtime", "webapp")).strip().lower()

            tmp_dir = tempfile.TemporaryDirectory(prefix="larp_phone_verify_", ignore_cleanup_errors=True)
            prof_path = Path(tmp_dir.name) / "profiles" / "default" / f"{expected_app_id}.json"
            prof_path.parent.mkdir(parents=True, exist_ok=True)
            prof_path.write_text(json.dumps({"enabled": True, "settings": {}}, indent=2), encoding="utf-8")
            data_dir = Path(tmp_dir.name) / "data"
            webview_dir = data_dir / "webview2"
            data_dir.mkdir(parents=True, exist_ok=True)

            phone_exe = find_larp_phone_exe(args.phone_exe)
            env = os.environ.copy()
            env["LARP_PHONE_CTRL_PIPE"] = ctrl_pipe
            env["LARP_PHONE_FRAME_PIPE"] = frame_pipe
            env["LARP_PHONE_APP_ID"] = expected_app_id
            env["LARP_PHONE_WIDTH"] = str(width)
            env["LARP_PHONE_HEIGHT"] = str(height)
            env["LARP_PHONE_APP_DIR"] = str(mf_path.parent)
            env["LARP_PHONE_DATA_DIR"] = str(data_dir)
            env["WEBVIEW2_USER_DATA_FOLDER"] = str(webview_dir)
            env["LARP_PHONE_PROFILE_PATH"] = str(prof_path)

            if runtime == "webapp":
                if not phone_exe:
                    record("spawn", False, "larp-phone.exe not found; build with `cargo build --release` or pass --phone-exe")
                    return 1
                spawn_argv = [str(phone_exe), "webapp-host", "--manifest", str(mf_path), "--mode", "phone"]
                cwd_path = mf_path.parent
            else:
                entry = mf.get("entry", {})
                raw_cmd = str(entry.get("cmd", "")).strip()
                cmd_args = list(entry.get("args", []))
                raw_cwd = str(entry.get("cwd", ".")).strip() or "."
                cmd_path = (mf_path.parent / raw_cmd).resolve() if not Path(raw_cmd).is_absolute() else Path(raw_cmd)
                cwd_path = (mf_path.parent / raw_cwd).resolve() if not Path(raw_cwd).is_absolute() else Path(raw_cwd)
                for ek, ev in (entry.get("env") or {}).items():
                    if isinstance(ek, str) and isinstance(ev, str):
                        env[ek] = ev.replace("{{data_dir}}", str(data_dir)).replace("{{app_dir}}", str(mf_path.parent))
                spawn_argv = [str(cmd_path), *cmd_args]

            print(f"[INFO] Spawning ({runtime}): {spawn_argv} (cwd={cwd_path})")
            child = subprocess.Popen(spawn_argv, cwd=str(cwd_path), env=env)

        conn = ctrl_srv.accept(timeout=args.timeout)
        if conn is None:
            record("ctrl_connect", False, f"No app connected to {ctrl_pipe} within {args.timeout}s")
            return 1
        record("ctrl_connect", True, f"Connected on {ctrl_pipe}")

        hello = conn.recv_json(timeout=5.0)
        if not hello or hello.get("type") != "hello":
            record("hello", False, f"Expected hello message, got {hello!r}")
            return 1

        app_id = str(hello.get("app_id", "")).strip()
        hw = int(hello.get("width") or width)
        hh = int(hello.get("height") or height)
        if not app_id or hw != width or hh != height:
            record("hello", False, f"Invalid hello fields: {hello!r}")
            return 1
        record("hello", True, f"app_id={app_id}, {hw}x{hh}")

        defaults = default_settings_from_manifest(mf)
        conn.send_json({
            "type": "welcome",
            "protocol_version": 1,
            "host_version": "mock-1.0.0-alpha.1",
            "features": ["hud_overlay_v1", "notify_silent_tag", "input_mode_v1"],
            "app_id": app_id,
            "active": True,
            "input_mode": "gamepad",
            "profile_set": "default",
            "settings": defaults,
        })
        conn.send_json({"type": "input_mode", "mode": "kbm"})
        conn.send_json({"type": "input_mode", "mode": "gamepad"})
        conn.send_json({"type": "lifecycle", "state": "focus"})

        ping_ts = int(time.time() * 1000)
        conn.send_json({"type": "ping", "ts": ping_ts})
        pong_ok = False
        extra_msgs: list[dict[str, Any]] = []
        ping_deadline = time.monotonic() + 3.0
        while time.monotonic() < ping_deadline:
            msg = conn.recv_json(timeout=0.3)
            if msg is None:
                continue
            if msg.get("type") == "pong" and msg.get("ts") == ping_ts:
                pong_ok = True
                break
            extra_msgs.append(msg)
        record("ping_pong", pong_ok, f"ts={ping_ts}" if pong_ok else "No matching pong within 3s")

        conn.send_json({"type": "config_update", "profile_set": "default", "settings": defaults})
        record("config_update", True, f"Sent {len(defaults)} setting(s)")

        frame_res = None
        hs_id = None
        frame_deadline = time.monotonic() + args.timeout
        while time.monotonic() < frame_deadline:
            try:
                m = conn.recv_json(timeout=0.05)
                if m:
                    extra_msgs.append(m)
            except ConnectionError:
                record("lpf1_frame", False, "App disconnected before producing a frame")
                return 1
            hs_id, _fcount, _ft, latest, non_blank = frame_srv.snapshot()
            if non_blank is not None:
                frame_res = non_blank
                break
            if latest is not None:
                frame_res = latest
            time.sleep(0.12)

        record(
            "lph1_handshake",
            hs_id == app_id,
            f"pipe app_id={hs_id!r}" if hs_id == app_id else f"Expected {app_id!r}, got {hs_id!r}",
        )

        if frame_res is None:
            record("lpf1_frame", False, f"No LPF1 512x1024 frame on {frame_pipe} within {args.timeout}s")
        else:
            meta, rgb = frame_res
            _, fcount, _, _, _ = frame_srv.snapshot()
            non_zero = any(b != 0 for b in rgb[::97])
            fmt_label = "BGRA8" if meta["format"] == LPF1_FORMAT_BGRA8 else "RGBA8"
            record("lpf1_frame", True, f"frames={fcount}, {meta['width']}x{meta['height']}, fmt={fmt_label}, non_black={non_zero}")
            if args.dump_png:
                out_png = Path(args.dump_png)
                write_png_rgb(out_png, width, height, rgb)
                print(f"[INFO] Saved screenshot -> {out_png.resolve()}")

        keys = [k.strip() for k in args.keys.split(",") if k.strip()]
        input_ok = True
        for k in keys:
            try:
                conn.send_json({"type": "input", "key": k, "phase": "press", "repeat": False})
                time.sleep(0.2)
                m = conn.recv_json(timeout=0.15)
                if m:
                    extra_msgs.append(m)
            except Exception as exc:
                input_ok = False
                record("input_keys", False, f"Error sending '{k}': {exc}")
                break
        if input_ok:
            record("input_keys", True, f"Sent keys {keys} cleanly")

        if args.test_exit:
            conn.send_json({"type": "input", "key": "back", "phase": "press", "repeat": False})
            got_exit = False
            ex_deadline = time.monotonic() + 2.5
            while time.monotonic() < ex_deadline:
                try:
                    m = conn.recv_json(timeout=0.2)
                except ConnectionError:
                    break
                if m and m.get("type") == "exit":
                    got_exit = True
                    break
                if m:
                    extra_msgs.append(m)
            record("voluntary_exit", got_exit, "Received exit on back" if got_exit else "No exit received")

        try:
            conn.send_json({"type": "lifecycle", "state": "blur"})
        except Exception:
            pass
        time.sleep(0.45)
        _, count_after_grace, _, _, _ = frame_srv.snapshot()
        time.sleep(0.6)
        _, count_later, _, _, _ = frame_srv.snapshot()
        idle_ok = count_later == count_after_grace
        record(
            "blur_idle",
            idle_ok,
            f"0 frames after blur grace (total={count_later})" if idle_ok else f"Still emitting frames after blur ({count_after_grace} -> {count_later})",
        )

        try:
            conn.send_json({"type": "lifecycle", "state": "terminate"})
        except Exception:
            pass
        if child is not None:
            try:
                rc = child.wait(timeout=4.0)
                record("terminate", True, f"Process exited cleanly (rc={rc})")
            except subprocess.TimeoutExpired:
                record("terminate", False, "Process did not exit within 4s; killing")
                child.kill()
        else:
            record("terminate", True, "Sent terminate (--wait-only)")

        if extra_msgs:
            print(f"[INFO] Observed app messages: {extra_msgs}")
        conn.close()
    finally:
        ctrl_srv.close()
        frame_srv.close()
        if child is not None and child.poll() is None:
            try:
                child.kill()
            except Exception:
                pass
        if tmp_dir is not None:
            tmp_dir.cleanup()

    passed = sum(1 for _, ok, _ in results if ok)
    failed = sum(1 for _, ok, _ in results if not ok)
    print(f"\nSUMMARY: {passed} passed, {failed} failed")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
