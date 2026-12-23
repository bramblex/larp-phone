use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::time::{Duration, Instant};

/// Single-endpoint multi-instance Windows Named Pipe for all Vice Phone App video streams.
pub const DEFAULT_FRAME_PIPE: &str = r"\\.\pipe\LarpPhoneFrame";

/// Handshake packet sent once immediately after connecting to `LARP_PHONE_FRAME_PIPE`.
pub const LPH1_MAGIC: [u8; 4] = *b"LPH1";
pub const LPH1_VERSION: u8 = 1;
pub const LPH1_HEADER_SIZE: usize = 8;
pub const MAX_APP_ID_LEN: usize = 128;

/// Fixed 16-byte frame header preceding each raw pixel buffer on `LARP_PHONE_FRAME_PIPE`.
pub const LPF1_MAGIC: [u8; 4] = *b"LPF1";
pub const LPF1_HEADER_SIZE: usize = 16;
/// Matches `LPS1` (`PIXEL_FORMAT_RGBA8 = 0`, `PIXEL_FORMAT_BGRA8 = 1`).
pub const LPF1_FORMAT_RGBA8: u8 = 0;
pub const LPF1_FORMAT_BGRA8: u8 = 1;
pub const LPF1_FLAG_FLIP_Y: u8 = 1 << 0;
pub const MAX_FRAME_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// `ERROR_PIPE_BUSY` on Windows when all currently created pipe instances are momentarily busy.
const WIN32_ERROR_PIPE_BUSY: i32 = 231;

/// `LPH1` connection handshake binding a Named Pipe instance to a specific `app_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lph1Handshake {
    pub version: u8,
    pub flags: u8,
    pub app_id: String,
}

impl Lph1Handshake {
    pub fn new(app_id: impl Into<String>) -> Self {
        Self {
            version: LPH1_VERSION,
            flags: 0,
            app_id: app_id.into(),
        }
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let id_bytes = self.app_id.as_bytes();
        if id_bytes.is_empty() || id_bytes.len() > MAX_APP_ID_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid app_id length: {}", id_bytes.len()),
            ));
        }
        let mut buf = Vec::with_capacity(LPH1_HEADER_SIZE + id_bytes.len());
        buf.extend_from_slice(&LPH1_MAGIC);
        buf.push(self.version);
        buf.push(self.flags);
        buf.extend_from_slice(&(id_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(id_bytes);
        Ok(buf)
    }

    /// Decodes the 8-byte `LPH1` fixed header and returns `(version, flags, app_id_len)`.
    pub fn decode_header(raw: &[u8; LPH1_HEADER_SIZE]) -> Option<(u8, u8, usize)> {
        if raw[0..4] != LPH1_MAGIC {
            return None;
        }
        let version = raw[4];
        if version != LPH1_VERSION {
            return None;
        }
        let flags = raw[5];
        let app_id_len = u16::from_le_bytes([raw[6], raw[7]]) as usize;
        if app_id_len == 0 || app_id_len > MAX_APP_ID_LEN {
            return None;
        }
        Some((version, flags, app_id_len))
    }
}

/// Fixed 16-byte `LPF1` frame header (little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lpf1FrameHeader {
    pub width: u16,
    pub height: u16,
    pub format: u8,
    pub flags: u8,
    pub len: u32,
}

impl Lpf1FrameHeader {
    pub fn new(width: u16, height: u16, format: u8, flags: u8) -> Self {
        let len = (width as u32)
            .saturating_mul(height as u32)
            .saturating_mul(4);
        Self {
            width,
            height,
            format,
            flags,
            len,
        }
    }

    pub fn encode(&self) -> [u8; LPF1_HEADER_SIZE] {
        let mut buf = [0u8; LPF1_HEADER_SIZE];
        buf[0..4].copy_from_slice(&LPF1_MAGIC);
        buf[4..6].copy_from_slice(&self.width.to_le_bytes());
        buf[6..8].copy_from_slice(&self.height.to_le_bytes());
        buf[8] = self.format;
        buf[9] = self.flags;
        buf[10..12].copy_from_slice(&0u16.to_le_bytes());
        buf[12..16].copy_from_slice(&self.len.to_le_bytes());
        buf
    }

    /// Strictly validates `LPF1` magic, format, and `len == width * height * 4`.
    pub fn decode(raw: &[u8; LPF1_HEADER_SIZE]) -> Option<Self> {
        if raw[0..4] != LPF1_MAGIC {
            return None;
        }
        let width = u16::from_le_bytes([raw[4], raw[5]]);
        let height = u16::from_le_bytes([raw[6], raw[7]]);
        let format = raw[8];
        let flags = raw[9];
        let len = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]);
        if width == 0 || height == 0 || format > LPF1_FORMAT_BGRA8 {
            return None;
        }
        let expected = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if expected != (len as usize) || expected > MAX_FRAME_PAYLOAD_BYTES {
            return None;
        }
        Some(Self {
            width,
            height,
            format,
            flags,
            len,
        })
    }
}

/// Converts an `RGBA8` frame buffer to `BGRA8` in-place (zero allocation).
pub fn convert_rgba_to_bgra_in_place(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
}

/// Vertically flips a packed 32-bpp image buffer in-place (zero allocation).
pub fn flip_y_in_place(buf: &mut [u8], width: usize, height: usize) {
    let row_bytes = width * 4;
    if row_bytes == 0 || height < 2 || buf.len() < row_bytes * height {
        return;
    }
    for y in 0..(height / 2) {
        let top = y * row_bytes;
        let bot = (height - 1 - y) * row_bytes;
        let (head, tail) = buf.split_at_mut(bot);
        head[top..top + row_bytes].swap_with_slice(&mut tail[..row_bytes]);
    }
}

/// Reusable blocking client for writing `LPH1` + `LPF1` frames to `\\.\pipe\LarpPhoneFrame`.
/// Uses pure standard library file I/O (`OpenOptions::write(true)` — zero Win32 FFI).
pub struct FramePipeClient {
    pipe_name: String,
    app_id: String,
    file: Option<File>,
}

impl FramePipeClient {
    pub fn new(pipe_name: impl Into<String>, app_id: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
            app_id: app_id.into(),
            file: None,
        }
    }

    pub fn from_env(default_app_id: impl Into<String>) -> Self {
        let pipe_name = std::env::var("LARP_PHONE_FRAME_PIPE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_FRAME_PIPE.to_string());
        let app_id = std::env::var("LARP_PHONE_APP_ID")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_app_id.into());
        Self::new(pipe_name, app_id)
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn is_connected(&self) -> bool {
        self.file.is_some()
    }

    pub fn close(&mut self) {
        self.file = None;
    }

    /// Connects to the single-endpoint multi-instance pipe (retrying transient `ERROR_PIPE_BUSY`)
    /// and sends the `LPH1` handshake.
    pub fn connect(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_millis(600);
        let mut last_err = None;
        let mut f = loop {
            match OpenOptions::new().write(true).open(&self.pipe_name) {
                Ok(file) => break file,
                Err(err) => {
                    let busy = err.raw_os_error() == Some(WIN32_ERROR_PIPE_BUSY)
                        || err.kind() == io::ErrorKind::WouldBlock;
                    if busy && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(25));
                        last_err = Some(err);
                        continue;
                    }
                    return Err(last_err.unwrap_or(err));
                }
            }
        };

        let hs = Lph1Handshake::new(&self.app_id).encode()?;
        if let Err(err) = f.write_all(&hs) {
            return Err(err);
        }
        self.file = Some(f);
        Ok(())
    }

    /// Writes a single `LPF1` frame (auto-connecting on first call or after pipe disconnect).
    pub fn send_frame(
        &mut self,
        width: u16,
        height: u16,
        format: u8,
        flags: u8,
        pixels: &[u8],
    ) -> io::Result<()> {
        let expected = (width as usize) * (height as usize) * 4;
        if pixels.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("pixel buffer size {} != expected {}", pixels.len(), expected),
            ));
        }
        if self.file.is_none() {
            self.connect()?;
        }
        let hdr = Lpf1FrameHeader::new(width, height, format, flags).encode();
        let res = if let Some(ref mut f) = self.file {
            f.write_all(&hdr).and_then(|_| f.write_all(pixels))
        } else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "pipe not connected"));
        };
        if let Err(err) = res {
            self.file = None;
            return Err(err);
        }
        Ok(())
    }

    pub fn send_bgra(&mut self, width: u16, height: u16, bgra: &[u8]) -> io::Result<()> {
        self.send_frame(width, height, LPF1_FORMAT_BGRA8, 0, bgra)
    }

    pub fn send_rgba(&mut self, width: u16, height: u16, rgba: &[u8]) -> io::Result<()> {
        self.send_frame(width, height, LPF1_FORMAT_RGBA8, 0, rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lph1_handshake_roundtrip() {
        let hs = Lph1Handshake::new("static-notes");
        let raw = hs.encode().expect("encode lph1");
        assert_eq!(raw.len(), LPH1_HEADER_SIZE + "static-notes".len());
        let hdr: [u8; LPH1_HEADER_SIZE] = raw[..LPH1_HEADER_SIZE].try_into().unwrap();
        let (ver, flags, id_len) = Lph1Handshake::decode_header(&hdr).expect("decode lph1 header");
        assert_eq!(ver, LPH1_VERSION);
        assert_eq!(flags, 0);
        assert_eq!(id_len, "static-notes".len());
        assert_eq!(&raw[LPH1_HEADER_SIZE..], b"static-notes");
    }

    #[test]
    fn lpf1_header_roundtrip_and_strict_len_check() {
        let hdr = Lpf1FrameHeader::new(512, 1024, LPF1_FORMAT_BGRA8, 0);
        assert_eq!(hdr.len, 512 * 1024 * 4);
        let raw = hdr.encode();
        assert_eq!(Lpf1FrameHeader::decode(&raw), Some(hdr));

        // Corrupt len -> must reject
        let mut bad = raw;
        bad[12..16].copy_from_slice(&(1234u32).to_le_bytes());
        assert_eq!(Lpf1FrameHeader::decode(&bad), None);

        // Corrupt format -> must reject
        let mut bad_fmt = raw;
        bad_fmt[8] = 9;
        assert_eq!(Lpf1FrameHeader::decode(&bad_fmt), None);
    }

    #[test]
    fn in_place_rgba_and_flip_y_transforms() {
        let mut buf = vec![
            10, 20, 30, 255, 40, 50, 60, 255, // row 0 (2 px)
            70, 80, 90, 255, 100, 110, 120, 255, // row 1 (2 px)
        ];
        convert_rgba_to_bgra_in_place(&mut buf);
        assert_eq!(&buf[0..4], &[30, 20, 10, 255]);
        assert_eq!(&buf[8..12], &[90, 80, 70, 255]);
        flip_y_in_place(&mut buf, 2, 2);
        assert_eq!(&buf[0..4], &[90, 80, 70, 255]);
        assert_eq!(&buf[8..12], &[30, 20, 10, 255]);
    }
}
