//! Minimal stdin-to-LPS1 Shared Memory sink binary for Node/Electron/script plugins.
//! Protocol on stdin:
//!   - 4-byte LE u32 `len == 0`                 : pause stream (`frame_seq = 0`)
//!   - 4-byte LE u32 `len == width * height * 4`: raw BGRA8 frame -> publish to LPS1 SHM

#[allow(dead_code)]
#[path = "../protocol.rs"]
mod protocol;
#[allow(dead_code)]
#[path = "../shm.rs"]
mod shm;

use std::io::{self, Read};
use std::time::Instant;

use crate::protocol::{DEFAULT_HEIGHT, DEFAULT_WIDTH};
use crate::shm::ShmWriter;

fn main() {
    let mut shm_name = std::env::var("LARP_PHONE_APP_SHM")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| r"Local\LarpPhoneApp_plugin".to_string());
    let mut width = std::env::var("LARP_PHONE_WIDTH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_WIDTH);
    let mut height = std::env::var("LARP_PHONE_HEIGHT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_HEIGHT);

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--shm" if i + 1 < args.len() => {
                shm_name = args[i + 1].clone();
                i += 2;
            }
            "--width" if i + 1 < args.len() => {
                if let Ok(v) = args[i + 1].parse() {
                    width = v;
                }
                i += 2;
            }
            "--height" if i + 1 < args.len() => {
                if let Ok(v) = args[i + 1].parse() {
                    height = v;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }

    let expected = (width as usize) * (height as usize) * 4;
    let Ok(mut writer) = ShmWriter::create(&shm_name, width, height) else {
        std::process::exit(1);
    };

    let start = Instant::now();
    writer.publish_idle(0, 0);

    let mut stdin = io::stdin().lock();
    let mut len_buf = [0u8; 4];
    let mut frame_buf = vec![0u8; expected];

    loop {
        if stdin.read_exact(&mut len_buf).is_err() {
            break;
        }
        let frame_len = u32::from_le_bytes(len_buf) as usize;
        let now_ms = start.elapsed().as_millis() as u64;
        if frame_len == 0 {
            writer.publish_idle(now_ms, 0);
            continue;
        }
        if frame_len == expected {
            if stdin.read_exact(&mut frame_buf).is_err() {
                break;
            }
            writer.publish_bgra(&frame_buf, now_ms, 0);
        } else {
            // Drain unexpected payload size safely
            let mut remaining = frame_len;
            let mut scratch = [0u8; 4096];
            while remaining > 0 {
                let take = remaining.min(scratch.len());
                if stdin.read_exact(&mut scratch[..take]).is_err() {
                    return;
                }
                remaining -= take;
            }
        }
    }
    writer.publish_idle(start.elapsed().as_millis() as u64, 0);
}
