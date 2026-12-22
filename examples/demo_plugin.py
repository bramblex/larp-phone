#!/usr/bin/env python3
"""
Minimal reference plugin for larp-phone-hub (WebSocket v1 + LPS1 Shared Memory).
Demonstrates:
  - Handshake (`hello` / `welcome`)
  - Handling the 10 standardized logical keys (`up/down/left/right/confirm/back/fn1/fn2/lb/rb`)
  - Voluntary exit (`{ "type": "exit" }`) on `back`
  - Pushing 512x1024 BGRA8 frames to dedicated plugin SHM (`Local\\LarpPhoneApp_demo`)
"""

import asyncio
import json
import mmap
import os
import struct
import time

try:
    import websockets
except ImportError:
    raise SystemExit("Install websockets first: pip install websockets")

WS_URL = os.environ.get("LARP_PHONE_HUB_WS", "ws://127.0.0.1:19880/ws")
APP_ID = os.environ.get("LARP_PHONE_APP_ID", "demo")
SHM_NAME = os.environ.get("LARP_PHONE_APP_SHM", r"Local\LarpPhoneApp_demo")
WIDTH = int(os.environ.get("LARP_PHONE_WIDTH", "512"))
HEIGHT = int(os.environ.get("LARP_PHONE_HEIGHT", "1024"))

HEADER_SIZE = 64
HEADER_FMT = "<4sIIIIIQQI20s"
COLORS = [
    (220, 90, 40),   # Blue-ish (BGRA)
    (80, 190, 60),   # Green
    (60, 80, 220),   # Red
    (40, 180, 230),  # Amber
]


def pack_header(seq: int, hb_ms: int) -> bytes:
    return struct.pack(
        HEADER_FMT,
        b"LPS1",
        1,
        WIDTH,
        HEIGHT,
        1,  # BGRA8
        WIDTH * 4,
        seq,
        hb_ms,
        0,
        b"\x00" * 20,
    )


async def main() -> None:
    frame_bytes = WIDTH * HEIGHT * 4
    shm = mmap.mmap(-1, HEADER_SIZE + frame_bytes, tagname=SHM_NAME, access=mmap.ACCESS_WRITE)
    seq = 0
    color_idx = 0
    active = False

    def push_solid(idx: int) -> None:
        nonlocal seq
        b, g, r = COLORS[idx % len(COLORS)]
        pixel = bytes([b, g, r, 255])
        seq += 1
        shm[HEADER_SIZE : HEADER_SIZE + frame_bytes] = pixel * (WIDTH * HEIGHT)
        shm[0:HEADER_SIZE] = pack_header(seq, int(time.monotonic() * 1000))

    try:
        async with websockets.connect(WS_URL) as ws:
            await ws.send(json.dumps({
                "type": "hello",
                "protocol_version": 1,
                "app_id": APP_ID,
                "name": "Demo Plugin",
                "shm_name": SHM_NAME,
                "width": WIDTH,
                "height": HEIGHT,
            }))

            async for raw in ws:
                msg = json.loads(raw)
                mtype = msg.get("type")
                if mtype == "welcome" and msg.get("active"):
                    active = True
                    push_solid(color_idx)
                elif mtype == "lifecycle":
                    st = msg.get("state")
                    if st == "focus":
                        active = True
                        push_solid(color_idx)
                    elif st in ("blur", "suspend"):
                        active = False
                        shm[0:HEADER_SIZE] = pack_header(0, int(time.monotonic() * 1000))
                    elif st == "terminate":
                        break
                elif mtype == "input" and active:
                    key = msg.get("key")
                    if key in ("left", "right", "up", "down", "confirm", "fn1", "fn2", "lb", "rb"):
                        color_idx = (color_idx + 1) % len(COLORS)
                        push_solid(color_idx)
                        await ws.send(json.dumps({"type": "toast", "text": f"Demo received key: {key}"}))
                    elif key == "back":
                        active = False
                        shm[0:HEADER_SIZE] = pack_header(0, int(time.monotonic() * 1000))
                        await ws.send(json.dumps({"type": "exit", "reason": "user_back"}))
                elif mtype == "ping":
                    await ws.send(json.dumps({"type": "pong", "ts": msg.get("ts", 0)}))
    finally:
        shm[0:HEADER_SIZE] = pack_header(0, int(time.monotonic() * 1000))
        shm.close()


if __name__ == "__main__":
    asyncio.run(main())
