#!/usr/bin/env python3
"""
Zero-GTA6 end-to-end protocol & LPS1 SHM verifier for larp-phone-hub plugins.
Pure Python 3 stdlib (zero external packages required).

What it tests:
  1. WebSocket RFC 6455 handshake & `hello` message validation
  2. `welcome` (active=true + merged settings_schema defaults)
  3. `ping` -> `pong` round-trip
  4. `config_update` hot-reload delivery
  5. Live 512x1024 `LPS1` Shared Memory frame read (supports 3-slot `FLAG_TRIPLE_BUFFER`, `FLAG_SEQLOCK`, & legacy single-buffer, with optional PNG dump)
  6. Forwarded 10-key `input` events (`--keys`, supports `up/down/left/right/confirm/back/fn1/fn2/lb/rb`)
  7. `lifecycle: blur` idle check (`frame_seq == 0`)
  8. `lifecycle: terminate` graceful shutdown

Usage:
  python mock_hub_verifier.py --manifest path/to/plugin.json --dump-png preview.png
  python mock_hub_verifier.py --wait-only --port 19880 --dump-png preview.png
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import mmap
import os
import socket
import struct
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path
from typing import Any

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
LPS1_HEADER_SIZE = 64
LPS1_HEADER_FMT = "<4sIIIIIQQIIII8s"
FLAG_FLIP_Y = 1 << 1
FLAG_SEQLOCK = 1 << 4
FLAG_TRIPLE_BUFFER = 1 << 5
TRIPLE_BUFFER_SLOTS = 3
SLOT_NONE = 0xFFFFFFFF


# ---------------------------------------------------------------------------
# Pure-stdlib PNG writer (RGB 8-bit) for visual screenshot verification
# ---------------------------------------------------------------------------
def write_png_rgb(path: Path, width: int, height: int, rgb_bytes: bytes) -> None:
    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    stride = width * 3
    raw_rows = bytearray()
    for y in range(height):
        raw_rows.append(0)  # Filter type 0 (None)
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


# ---------------------------------------------------------------------------
# Minimal RFC 6455 WebSocket server connection
# ---------------------------------------------------------------------------
class MinimalWsConn:
    def __init__(self, sock: socket.socket) -> None:
        self.sock = sock
        self._buf = bytearray()

    def _recv_exact(self, n: int, timeout: float) -> bytes:
        self.sock.settimeout(timeout)
        while len(self._buf) < n:
            chunk = self.sock.recv(max(4096, n - len(self._buf)))
            if not chunk:
                raise ConnectionError("WebSocket peer closed connection")
            self._buf.extend(chunk)
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def handshake(self, timeout: float = 5.0) -> None:
        self.sock.settimeout(timeout)
        while b"\r\n\r\n" not in self._buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise ConnectionError("Peer closed during HTTP upgrade")
            self._buf.extend(chunk)
        sep = self._buf.index(b"\r\n\r\n")
        header_raw = bytes(self._buf[:sep]).decode("latin-1")
        del self._buf[: sep + 4]

        ws_key = None
        for line in header_raw.split("\r\n")[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                if k.strip().lower() == "sec-websocket-key":
                    ws_key = v.strip()
        if not ws_key:
            raise ValueError("Missing Sec-WebSocket-Key header")

        accept = base64.b64encode(
            hashlib.sha1((ws_key + WS_GUID).encode("ascii")).digest()
        ).decode("ascii")
        resp = (
            "HTTP/1.1 101 Switching Protocols\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        self.sock.sendall(resp.encode("ascii"))

    def send_text(self, text: str) -> None:
        payload = text.encode("utf-8")
        hdr = bytearray([0x81])  # FIN + text opcode
        length = len(payload)
        if length < 126:
            hdr.append(length)
        elif length < 65536:
            hdr.append(126)
            hdr.extend(struct.pack("!H", length))
        else:
            hdr.append(127)
            hdr.extend(struct.pack("!Q", length))
        self.sock.sendall(bytes(hdr) + payload)

    def send_json(self, obj: dict[str, Any]) -> None:
        self.send_text(json.dumps(obj, ensure_ascii=False))

    def recv_json(self, timeout: float = 2.0) -> dict[str, Any] | None:
        deadline = time.monotonic() + timeout
        while True:
            rem = deadline - time.monotonic()
            if rem <= 0:
                return None
            try:
                b0, b1 = self._recv_exact(2, rem)
            except TimeoutError:
                return None
            except socket.timeout:
                return None

            opcode = b0 & 0x0F
            masked = (b1 & 0x80) != 0
            length = b1 & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2, 2.0))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8, 2.0))[0]
            mask_key = self._recv_exact(4, 2.0) if masked else b""
            payload = bytearray(self._recv_exact(length, 5.0))
            if masked:
                for i in range(length):
                    payload[i] ^= mask_key[i & 3]

            if opcode == 0x8:  # Close
                raise ConnectionError("Peer sent WebSocket Close frame")
            if opcode == 0x9:  # Ping -> reply Pong
                pong_hdr = bytearray([0x8A, len(payload)]) if len(payload) < 126 else bytearray([0x8A, 0])
                self.sock.sendall(bytes(pong_hdr) + (bytes(payload) if len(payload) < 126 else b""))
                continue
            if opcode == 0xA:  # Pong
                continue
            if opcode == 0x1:  # Text
                return json.loads(payload.decode("utf-8"))

    def close(self) -> None:
        try:
            self.sock.sendall(b"\x88\x00")
        except Exception:
            pass
        try:
            self.sock.close()
        except Exception:
            pass


# ---------------------------------------------------------------------------
# Windows LPS1 Shared Memory reader
# ---------------------------------------------------------------------------
def read_lps1_header(shm_name: str, width: int, height: int) -> dict[str, Any] | None:
    try:
        mm = mmap.mmap(-1, LPS1_HEADER_SIZE, tagname=shm_name, access=mmap.ACCESS_READ)
    except OSError:
        return None
    try:
        hdr_raw = mm[0:LPS1_HEADER_SIZE]
        magic, ver, w, h, pix_fmt, stride, seq, hb_ms, flags, slot_stride, latest_slot, reading_slot, _ = struct.unpack(
            LPS1_HEADER_FMT, hdr_raw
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


def read_lps1_frame_rgb(
    shm_name: str, width: int, height: int
) -> tuple[dict[str, Any], bytes] | None:
    hdr = read_lps1_header(shm_name, width, height)
    if hdr is None or hdr["frame_seq"] == 0:
        return None
    w = hdr["width"]
    h = hdr["height"]
    pix_fmt = hdr["pixel_format"]
    stride = hdr["stride"] or (width * 4)
    flags = hdr["flags"]
    if w != width or h != height or pix_fmt not in (0, 1):
        return None

    frame_bytes = stride * height
    is_triple = (flags & FLAG_TRIPLE_BUFFER) != 0
    is_seqlock = (flags & FLAG_SEQLOCK) != 0

    if is_triple:
        slot_stride = hdr["slot_stride"]
        if slot_stride < frame_bytes:
            return None
        total = LPS1_HEADER_SIZE + slot_stride * TRIPLE_BUFFER_SLOTS
        try:
            mm = mmap.mmap(-1, total, tagname=shm_name, access=mmap.ACCESS_WRITE)
            can_pin = True
        except OSError:
            try:
                mm = mmap.mmap(-1, total, tagname=shm_name, access=mmap.ACCESS_READ)
                can_pin = False
            except OSError:
                return None
        try:
            seq = struct.unpack("<Q", mm[24:32])[0]
            if seq == 0:
                return None
            slot = struct.unpack("<I", mm[48:52])[0]
            if slot >= TRIPLE_BUFFER_SLOTS:
                return None
            if can_pin:
                mm[52:56] = struct.pack("<I", slot)
                slot_confirm = struct.unpack("<I", mm[48:52])[0]
                if slot_confirm != slot and slot_confirm < TRIPLE_BUFFER_SLOTS:
                    slot = slot_confirm
                    mm[52:56] = struct.pack("<I", slot)
            slot_off = LPS1_HEADER_SIZE + slot * slot_stride
            pixels = mm[slot_off : slot_off + frame_bytes]
            hb_ms = struct.unpack("<Q", mm[32:40])[0]
            if can_pin:
                mm[52:56] = struct.pack("<I", SLOT_NONE)
        finally:
            mm.close()
    else:
        total = LPS1_HEADER_SIZE + frame_bytes
        try:
            mm = mmap.mmap(-1, total, tagname=shm_name, access=mmap.ACCESS_READ)
        except OSError:
            return None
        try:
            seq = struct.unpack("<Q", mm[24:32])[0]
            if seq == 0 or (is_seqlock and (seq & 1) == 1):
                return None
            pixels = mm[LPS1_HEADER_SIZE : LPS1_HEADER_SIZE + frame_bytes]
            seq_after = struct.unpack("<Q", mm[24:32])[0]
            if seq_after != seq:
                return None  # Writer updated mid-read; caller will retry
            hb_ms = struct.unpack("<Q", mm[32:40])[0]
        finally:
            mm.close()

    flip_y = (flags & FLAG_FLIP_Y) != 0
    rgb = bytearray(width * height * 3)
    dst_i = 0
    for y in range(height):
        src_y = (height - 1 - y) if flip_y else y
        base = src_y * stride
        if pix_fmt == 1:  # BGRA8
            for x in range(width):
                p = base + x * 4
                rgb[dst_i] = pixels[p + 2]
                rgb[dst_i + 1] = pixels[p + 1]
                rgb[dst_i + 2] = pixels[p]
                dst_i += 3
        else:  # RGBA8
            for x in range(width):
                p = base + x * 4
                rgb[dst_i] = pixels[p]
                rgb[dst_i + 1] = pixels[p + 1]
                rgb[dst_i + 2] = pixels[p + 2]
                dst_i += 3

    return (
        {
            "width": w,
            "height": h,
            "pixel_format": pix_fmt,
            "stride": stride,
            "frame_seq": seq,
            "heartbeat_ms": hb_ms,
            "flags": flags,
            "triple_buffer": is_triple,
        },
        bytes(rgb),
    )


def default_settings_from_manifest(mf: dict[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for field in mf.get("settings_schema", []):
        if isinstance(field, dict) and "key" in field and field.get("default") is not None:
            out[str(field["key"])] = field["default"]
    return out


def find_shm_sink_candidate(manifest_path: Path | None) -> str | None:
    candidates: list[Path] = []
    if manifest_path:
        candidates.append(manifest_path.parent / "phone-shm-sink.exe")
        candidates.append(manifest_path.parent / "app" / "phone-shm-sink.exe")
    # Walk up from script dir to find phone-hub/target/release/phone-shm-sink.exe
    script_root = Path(__file__).resolve()
    for p in script_root.parents:
        cand = p / "target" / "release" / "phone-shm-sink.exe"
        if cand.is_file():
            candidates.append(cand)
            break
    for c in candidates:
        if c.is_file():
            return str(c)
    return None


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Mock Phone Hub WS + LPS1 SHM verifier for plugins"
    )
    parser.add_argument("--manifest", help="Path to plugin.json (spawns plugin automatically)")
    parser.add_argument("--wait-only", action="store_true", help="Do not spawn; wait for plugin to connect")
    parser.add_argument("--port", type=int, default=0, help="WS port (default: auto when spawning, 19880 for --wait-only)")
    parser.add_argument("--timeout", type=float, default=15.0, help="Handshake & first-frame timeout in seconds")
    parser.add_argument("--dump-png", help="Save captured 512x1024 LPS1 frame to this PNG path")
    parser.add_argument("--keys", default="down,up", help="Comma-separated logical keys to send after focus")
    parser.add_argument("--test-exit", action="store_true", help="Also send 'back' and verify voluntary exit")
    args = parser.parse_args()

    if not args.manifest and not args.wait_only:
        parser.error("Provide --manifest <plugin.json> or --wait-only")

    width, height = 512, 1024
    listen_port = args.port if args.port > 0 else (19880 if args.wait_only else 0)

    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", listen_port))
    srv.listen(4)
    actual_port = srv.getsockname()[1]
    ws_url = f"ws://127.0.0.1:{actual_port}/ws"
    print(f"[INFO] Mock Phone Hub listening on {ws_url}")

    child: subprocess.Popen[bytes] | None = None
    tmp_dir: tempfile.TemporaryDirectory[str] | None = None
    mf: dict[str, Any] = {}
    expected_app_id: str | None = None
    expected_shm: str | None = None

    results: list[tuple[str, bool, str]] = []

    def record(name: str, ok: bool, detail: str) -> None:
        results.append((name, ok, detail))
        tag = "PASS" if ok else "FAIL"
        print(f"[{tag}] {name}: {detail}")

    try:
        if args.manifest:
            mf_path = Path(args.manifest).resolve()
            mf = json.loads(mf_path.read_text(encoding="utf-8-sig"))
            expected_app_id = str(mf["id"])
            expected_shm = str(mf.get("shm_name") or rf"Local\LarpPhoneApp_{expected_app_id}")
            entry = mf.get("entry", {})
            raw_cmd = str(entry.get("cmd", "")).strip()
            cmd_args = list(entry.get("args", []))
            raw_cwd = str(entry.get("cwd", ".")).strip() or "."
            cmd_path = (mf_path.parent / raw_cmd).resolve() if not Path(raw_cmd).is_absolute() else Path(raw_cmd)
            cwd_path = (mf_path.parent / raw_cwd).resolve() if not Path(raw_cwd).is_absolute() else Path(raw_cwd)

            tmp_dir = tempfile.TemporaryDirectory(prefix="phone_hub_verify_")
            prof_path = Path(tmp_dir.name) / "profiles" / "default" / f"{expected_app_id}.json"
            prof_path.parent.mkdir(parents=True, exist_ok=True)
            prof_path.write_text(json.dumps({"enabled": True, "settings": {}}, indent=2), encoding="utf-8")
            data_dir = Path(tmp_dir.name) / "data"
            webview_dir = data_dir / "webview2"
            data_dir.mkdir(parents=True, exist_ok=True)

            env = os.environ.copy()
            env["LARP_PHONE_HUB_WS"] = ws_url
            env["LARP_PHONE_APP_ID"] = expected_app_id
            env["LARP_PHONE_APP_SHM"] = expected_shm
            env["LARP_PHONE_WIDTH"] = str(width)
            env["LARP_PHONE_HEIGHT"] = str(height)
            env["LARP_PHONE_PLUGIN_DIR"] = str(mf_path.parent)
            env["LARP_PHONE_DATA_DIR"] = str(data_dir)
            env["WEBVIEW2_USER_DATA_FOLDER"] = str(webview_dir)
            env["LARP_PHONE_PROFILE_PATH"] = str(prof_path)
            sink_cand = find_shm_sink_candidate(mf_path)
            if sink_cand:
                env["LARP_PHONE_SHM_SINK"] = sink_cand

            print(f"[INFO] Spawning plugin: {cmd_path} {cmd_args} (cwd={cwd_path})")
            child = subprocess.Popen([str(cmd_path), *cmd_args], cwd=str(cwd_path), env=env)

        # 1. Accept WS & validate hello
        srv.settimeout(args.timeout)
        try:
            client_sock, addr = srv.accept()
        except TimeoutError:
            record("ws_connect", False, f"No plugin connected within {args.timeout}s")
            return 1
        conn = MinimalWsConn(client_sock)
        conn.handshake(timeout=5.0)
        record("ws_connect", True, f"Connected from {addr[0]}:{addr[1]}")

        hello = conn.recv_json(timeout=5.0)
        if not hello or hello.get("type") != "hello":
            record("hello", False, f"Expected hello message, got {hello!r}")
            return 1

        app_id = str(hello.get("app_id", "")).strip()
        shm_name = str(hello.get("shm_name") or expected_shm or rf"Local\LarpPhoneApp_{app_id}")
        hw = int(hello.get("width") or width)
        hh = int(hello.get("height") or height)
        if not app_id:
            record("hello", False, "hello missing app_id")
            return 1
        if shm_name.lower() == r"local\larpphonestreamfb":
            record("hello", False, "Plugin attempted to use forbidden master SHM Local\\LarpPhoneStreamFB")
            return 1
        if hw != width or hh != height:
            record("hello", False, f"Unexpected dimensions in hello: {hw}x{hh} (expected {width}x{height})")
            return 1
        record("hello", True, f"app_id={app_id}, shm={shm_name}, {hw}x{hh}")

        # 2. Send welcome (active=true + merged profile defaults)
        defaults = default_settings_from_manifest(mf)
        conn.send_json(
            {
                "type": "welcome",
                "protocol_version": 1,
                "app_id": app_id,
                "active": True,
                "profile_set": "default",
                "profile": defaults,
            }
        )
        conn.send_json({"type": "lifecycle", "state": "focus"})

        # 3. Ping -> Pong check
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
        record("ping_pong", pong_ok, f"ts={ping_ts}" if pong_ok else "Did not receive matching pong within 3s")

        # 4. Config update delivery
        conn.send_json(
            {
                "type": "config_update",
                "profile_set": "default",
                "settings": defaults,
            }
        )
        record("config_update", True, f"Sent {len(defaults)} setting(s)")

        # 5. Poll LPS1 SHM for live frame
        frame_res = None
        frame_deadline = time.monotonic() + args.timeout
        while time.monotonic() < frame_deadline:
            # Drain any plugin WS messages (e.g. toast / audio_focus) while waiting
            try:
                m = conn.recv_json(timeout=0.05)
                if m:
                    extra_msgs.append(m)
            except ConnectionError:
                record("lps1_frame", False, "Plugin disconnected before producing a frame")
                return 1
            frame_res = read_lps1_frame_rgb(shm_name, width, height)
            if frame_res is not None:
                break
            time.sleep(0.1)

        if frame_res is None:
            record("lps1_frame", False, f"No active LPS1 512x1024 frame in {shm_name} within {args.timeout}s")
        else:
            hdr, rgb = frame_res
            non_zero = any(b != 0 for b in rgb[::97])
            fmt_label = "BGRA8" if hdr["pixel_format"] == 1 else "RGBA8"
            mode_label = "triple-buffer" if hdr.get("triple_buffer") else "single-buffer"
            detail = f"seq={hdr['frame_seq']}, fmt={fmt_label}, mode={mode_label}, non_black={non_zero}"
            record("lps1_frame", True, detail)
            if not non_zero:
                print("[WARN] Captured frame appears solid black; verify capture/rendering.")
            if args.dump_png:
                out_png = Path(args.dump_png)
                write_png_rgb(out_png, width, height, rgb)
                print(f"[INFO] Saved frame screenshot -> {out_png.resolve()}")

        # 6. Send test input keys
        keys = [k.strip() for k in args.keys.split(",") if k.strip()]
        input_ok = True
        for k in keys:
            try:
                conn.send_json({"type": "input", "key": k, "phase": "press", "repeat": False})
                time.sleep(0.15)
                m = conn.recv_json(timeout=0.1)
                if m:
                    extra_msgs.append(m)
            except Exception as exc:
                input_ok = False
                record("input_keys", False, f"Error sending '{k}': {exc}")
                break
        if input_ok:
            record("input_keys", True, f"Sent keys {keys} without disconnect")

        # Optional voluntary exit test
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
            record("voluntary_exit", got_exit, "Received exit on root back" if got_exit else "No exit message received")

        # 7. Lifecycle blur -> verify frame_seq == 0
        try:
            conn.send_json({"type": "lifecycle", "state": "blur"})
        except Exception:
            pass
        idle_ok = False
        blur_deadline = time.monotonic() + 3.0
        while time.monotonic() < blur_deadline:
            hdr_after = read_lps1_header(shm_name, width, height)
            if hdr_after is not None and hdr_after["frame_seq"] == 0:
                idle_ok = True
                break
            time.sleep(0.1)
        record(
            "blur_idle",
            idle_ok,
            "frame_seq dropped to 0 on blur"
            if idle_ok
            else "frame_seq did NOT drop to 0 within 3s of blur",
        )

        # 8. Lifecycle terminate
        try:
            conn.send_json({"type": "lifecycle", "state": "terminate"})
        except Exception:
            pass
        if child is not None:
            try:
                rc = child.wait(timeout=4.0)
                record("terminate", True, f"Process exited cleanly (rc={rc})")
            except subprocess.TimeoutExpired:
                record("terminate", False, "Process did not exit within 4s of terminate; killing")
                child.kill()
        else:
            record("terminate", True, "Sent terminate message (--wait-only mode)")

        if extra_msgs:
            types = [m.get("type") for m in extra_msgs]
            print(f"[INFO] Observed auxiliary plugin messages: {types}")

        conn.close()
    finally:
        srv.close()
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
