//! Single-line Vice Phone HUD capsule (`Place::PhoneHud`) rasterizer and layout types.
//!
//! Keeps type signatures compatible with the shared `phone_stream.rs` module while
//! producing premultiplied `larp_overlay::Picture` textures for VODKA's GPU blend pass.

use larp_overlay::Picture;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Band {
    Plain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Heading,
    Rgb([u8; 3]),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Span {
    pub column: u16,
    pub text: String,
    pub tone: Tone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub band: Band,
    pub spans: Vec<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Panel {
    pub columns: u16,
    pub rows: Vec<Row>,
}

/// Layout & accent settings for the single-line Vice Phone HUD capsule (`Place::PhoneHud`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PhoneHudLayout {
    pub anchor: u8,
    pub scale_pct: u16,
    pub offset_x: i32,
    pub offset_y: i32,
    pub accent_rgb: [u8; 3],
}

impl Default for PhoneHudLayout {
    fn default() -> Self {
        Self {
            anchor: 0,
            scale_pct: 100,
            offset_x: 0,
            offset_y: 16,
            accent_rgb: [255, 46, 147],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PhoneHudView {
    pub panel: Panel,
    pub layout: PhoneHudLayout,
}

/// Straight-alpha Porter-Duff `src-over` composite onto `[r, g, b, a]`.
fn blend_straight_over(dst: [u8; 4], src_rgb: [f32; 3], src_a: f32) -> [u8; 4] {
    let sa = src_a.clamp(0.0, 1.0);
    if sa <= 1e-4 {
        return dst;
    }
    let da = f32::from(dst[3]) / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 1e-6 {
        return [0, 0, 0, 0];
    }
    let inv = 1.0 - sa;
    let out_r = (src_rgb[0] * sa + f32::from(dst[0]) * da * inv) / out_a;
    let out_g = (src_rgb[1] * sa + f32::from(dst[1]) * da * inv) / out_a;
    let out_b = (src_rgb[2] * sa + f32::from(dst[2]) * da * inv) / out_a;
    [
        out_r.round().clamp(0.0, 255.0) as u8,
        out_g.round().clamp(0.0, 255.0) as u8,
        out_b.round().clamp(0.0, 255.0) as u8,
        (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

#[cfg(windows)]
mod phone_capsule_gdi {
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::SIZE;
    use windows_sys::Win32::Graphics::Gdi::*;

    const FW_BOLD_WEIGHT: i32 = 700;
    const SS: u32 = 3;

    fn pick_installed(families: &[&str]) -> Vec<u16> {
        let to_wide = |name: &str| name.encode_utf16().chain([0]).collect::<Vec<u16>>();
        // SAFETY: self-owned memory DC and temporary HFONT, released before returning.
        let found = unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return to_wide(families[0]);
            }
            let found = families.iter().copied().find(|family| {
                let asked = to_wide(family);
                let font = CreateFontW(
                    -24,
                    0,
                    0,
                    0,
                    FW_BOLD_WEIGHT,
                    0,
                    0,
                    0,
                    u32::from(DEFAULT_CHARSET),
                    u32::from(OUT_TT_PRECIS),
                    u32::from(CLIP_DEFAULT_PRECIS),
                    u32::from(ANTIALIASED_QUALITY),
                    u32::from(VARIABLE_PITCH | FF_SWISS),
                    asked.as_ptr(),
                );
                if font.is_null() {
                    return false;
                }
                let old = SelectObject(dc, font);
                let mut got = [0u16; 64];
                let len = GetTextFaceW(dc, got.len() as i32, got.as_mut_ptr());
                SelectObject(dc, old);
                DeleteObject(font);
                let len = usize::try_from(len).unwrap_or(0).min(got.len());
                String::from_utf16_lossy(&got[..len])
                    .trim_end_matches('\0')
                    .eq_ignore_ascii_case(family)
            });
            DeleteDC(dc);
            found
        };
        to_wide(found.unwrap_or(families[0]))
    }

    fn capsule_face(traditional_cjk: bool) -> &'static [u16] {
        static FACE_SC: OnceLock<Vec<u16>> = OnceLock::new();
        static FACE_TC: OnceLock<Vec<u16>> = OnceLock::new();
        if traditional_cjk {
            FACE_TC.get_or_init(|| {
                pick_installed(&["Microsoft JhengHei", "Microsoft JhengHei UI", "Microsoft YaHei", "Segoe UI"])
            })
        } else {
            FACE_SC.get_or_init(|| {
                pick_installed(&["Microsoft YaHei", "Microsoft YaHei UI", "Segoe UI", "SimHei"])
            })
        }
    }

    pub(super) struct RasterSpan {
        pub x: u32,
        pub w: u32,
        pub h: u32,
        pub color: [u8; 3],
        pub mask: Vec<u8>,
    }

    /// Rasterizes proportional bold Microsoft YaHei spans at 3x supersampling on a shared baseline.
    pub(super) fn rasterize_spans(
        spans: &[(&str, [u8; 3])],
        font_px: u32,
        traditional_cjk: bool,
    ) -> Option<(u32, u32, Vec<RasterSpan>)> {
        if spans.is_empty() || font_px == 0 {
            return None;
        }
        let face = capsule_face(traditional_cjk);
        let ss = SS as i32;
        let font_hi = -((font_px * SS) as i32);
        let gap_px = ((font_px as f32) * 0.44).round().max(6.0) as u32;

        // SAFETY: self-owned DC, HFONT, and DIBSection all deleted before returning.
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let font = CreateFontW(
                font_hi,
                0,
                0,
                0,
                FW_BOLD_WEIGHT,
                0,
                0,
                0,
                u32::from(DEFAULT_CHARSET),
                u32::from(OUT_TT_PRECIS),
                u32::from(CLIP_DEFAULT_PRECIS),
                u32::from(ANTIALIASED_QUALITY),
                u32::from(VARIABLE_PITCH | FF_SWISS),
                face.as_ptr(),
            );
            if font.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old_font = SelectObject(dc, font);

            let mut wide_spans: Vec<(Vec<u16>, [u8; 3], u32, u32)> = Vec::with_capacity(spans.len());
            let mut max_h_hi = (font_px * SS) as i32;
            let mut max_w_hi = 1i32;

            for &(text, color) in spans {
                if text.is_empty() {
                    continue;
                }
                let wide: Vec<u16> = text.encode_utf16().collect();
                let mut sz = SIZE { cx: 0, cy: 0 };
                GetTextExtentPoint32W(dc, wide.as_ptr(), wide.len() as i32, &mut sz);
                let w_hi = (sz.cx.max(1) + ss * 2).min(4096);
                let h_hi = sz.cy.max((font_px * SS) as i32).min(512);
                max_w_hi = max_w_hi.max(w_hi);
                max_h_hi = max_h_hi.max(h_hi);
                wide_spans.push((wide, color, w_hi as u32, h_hi as u32));
            }

            if wide_spans.is_empty() {
                SelectObject(dc, old_font);
                DeleteObject(font);
                DeleteDC(dc);
                return None;
            }

            let dib_w = ((max_w_hi as u32).div_ceil(SS) * SS).max(SS);
            let dib_h = ((max_h_hi as u32).div_ceil(SS) * SS).max(SS);
            let line_h = dib_h / SS;

            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = dib_w as i32;
            bi.bmiHeader.biHeight = -(dib_h as i32);
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = BI_RGB;

            let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits_ptr, std::ptr::null_mut(), 0);
            if bmp.is_null() || bits_ptr.is_null() {
                if !bmp.is_null() {
                    DeleteObject(bmp);
                }
                SelectObject(dc, old_font);
                DeleteObject(font);
                DeleteDC(dc);
                return None;
            }
            let old_bmp = SelectObject(dc, bmp);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, 0x00FF_FFFF);

            let total_hi = (dib_w * dib_h) as usize;
            let mut out = Vec::with_capacity(wide_spans.len());
            let mut cursor_x = 0u32;

            for (idx, (wide, color, span_w_hi, _span_h_hi)) in wide_spans.into_iter().enumerate() {
                if idx > 0 {
                    cursor_x += gap_px;
                }
                std::ptr::write_bytes(bits_ptr.cast::<u32>(), 0, total_hi);
                TextOutW(dc, ss, 0, wide.as_ptr(), wide.len() as i32);
                GdiFlush();

                let span_w = span_w_hi.div_ceil(SS).min(dib_w / SS).max(1);
                let raw = std::slice::from_raw_parts(bits_ptr.cast::<u32>(), total_hi);
                let mut mask = vec![0u8; (span_w * line_h) as usize];
                let samples = SS * SS;
                for y in 0..line_h {
                    let sy0 = y * SS;
                    for x in 0..span_w {
                        let sx0 = x * SS;
                        let mut sum = 0u32;
                        for dy in 0..SS {
                            let row_off = ((sy0 + dy) * dib_w + sx0) as usize;
                            for dx in 0..SS {
                                let p = raw[row_off + dx as usize];
                                let r = (p >> 16) & 0xFF;
                                let g = (p >> 8) & 0xFF;
                                let b = p & 0xFF;
                                sum += (r + 2 * g + b) / 4;
                            }
                        }
                        mask[(y * span_w + x) as usize] = ((sum + samples / 2) / samples).min(255) as u8;
                    }
                }
                out.push(RasterSpan { x: cursor_x, w: span_w, h: line_h, color, mask });
                cursor_x += span_w;
            }

            SelectObject(dc, old_bmp);
            DeleteObject(bmp);
            SelectObject(dc, old_font);
            DeleteObject(font);
            DeleteDC(dc);

            Some((cursor_x.max(1), line_h.max(1), out))
        }
    }
}

/// Renders a single-line Vice Phone translucent dark-glass pill capsule as premultiplied `Picture`.
pub(super) fn raster_phone_capsule(panel: &Panel, scale: f32, accent: [u8; 3]) -> Option<Picture> {
    let font_px = (22.0 * scale).round().clamp(14.0, 72.0) as u32;
    let spans: Vec<(&str, [u8; 3])> = panel
        .rows
        .first()
        .map(|row| {
            row.spans
                .iter()
                .filter(|s| !s.text.trim().is_empty())
                .map(|s| {
                    let colour = match s.tone {
                        Tone::Heading => [250, 251, 255],
                        Tone::Rgb(rgb) => rgb,
                    };
                    (s.text.as_str(), colour)
                })
                .collect()
        })
        .unwrap_or_default();

    if spans.is_empty() {
        return None;
    }

    #[cfg(windows)]
    let gdi_spans = {
        let is_zh_tw = larp_core::i18n::language() == "zh-TW";
        phone_capsule_gdi::rasterize_spans(&spans, font_px, is_zh_tw)
    };
    #[cfg(not(windows))]
    let gdi_spans: Option<(u32, u32, Vec<()>)> = None;

    let (w, h, text_left, text_top) = if let Some((tw, th, _)) = &gdi_spans {
        let pad_y = (font_px as f32 * 0.36).round().clamp(6.0, 26.0) as u32;
        let pad_x = (font_px as f32 * 1.0).round().clamp(16.0, 64.0) as u32;
        let w = (tw + pad_x * 2).max(48);
        let h = (th + pad_y * 2).max(28);
        (w, h, pad_x, (h.saturating_sub(*th)) / 2)
    } else {
        let approx_cols: usize = spans.iter().map(|(s, _)| larp_core::i18n::display_width(s)).sum();
        let tw = ((approx_cols as f32 * font_px as f32 * 0.6).round() as u32).max(32);
        let pad_y = (font_px as f32 * 0.36).round().clamp(6.0, 26.0) as u32;
        let pad_x = (font_px as f32 * 1.0).round().clamp(16.0, 64.0) as u32;
        let w = (tw + pad_x * 2).max(48);
        let h = (font_px + pad_y * 2).max(28);
        (w, h, pad_x, pad_y)
    };

    let radius = (h as f32) * 0.5;
    let cx_left = radius.min(w as f32 * 0.5);
    let cx_right = (w as f32 - radius).max(cx_left);
    let cy = h as f32 * 0.5;
    let rim_w = (1.5 * scale).clamp(1.2, 2.6);
    let mut rgba = vec![[0u8; 4]; (w * h) as usize];
    let mut pill_cov = vec![0.0f32; (w * h) as usize];

    for y in 0..h {
        let dy = (y as f32 + 0.5) - cy;
        let v_frac = (y as f32 + 0.5) / (h as f32);
        let glass_rgb = [
            20.0 - 10.0 * v_frac,
            16.0 - 8.0 * v_frac,
            34.0 - 14.0 * v_frac,
        ];
        let sheen = ((1.0 - v_frac * 3.8).max(0.0)) * 0.08;
        let glass_rgb = [
            glass_rgb[0] + (255.0 - glass_rgb[0]) * sheen,
            glass_rgb[1] + (255.0 - glass_rgb[1]) * sheen,
            glass_rgb[2] + (255.0 - glass_rgb[2]) * sheen,
        ];
        let glass_a = 156.0f32;

        let rim_t = 0.80f32;
        let rim_rgb = [
            glass_rgb[0] * (1.0 - rim_t) + f32::from(accent[0]) * rim_t,
            glass_rgb[1] * (1.0 - rim_t) + f32::from(accent[1]) * rim_t,
            glass_rgb[2] * (1.0 - rim_t) + f32::from(accent[2]) * rim_t,
        ];
        let rim_a = 216.0f32;

        let row_off = (y * w) as usize;
        for x in 0..w {
            let px = x as f32 + 0.5;
            let dx = if px < cx_left {
                px - cx_left
            } else if px > cx_right {
                px - cx_right
            } else {
                0.0
            };
            let dist = (dx * dx + dy * dy).sqrt() - (radius - 0.5);
            if dist >= 0.75 {
                continue;
            }
            let edge_cov = (0.75 - dist).clamp(0.0, 1.0);
            let idx = row_off + x as usize;
            pill_cov[idx] = edge_cov;

            let rim_mix = ((dist + rim_w + 0.5) / 1.0).clamp(0.0, 1.0);
            let r = glass_rgb[0] * (1.0 - rim_mix) + rim_rgb[0] * rim_mix;
            let g = glass_rgb[1] * (1.0 - rim_mix) + rim_rgb[1] * rim_mix;
            let b = glass_rgb[2] * (1.0 - rim_mix) + rim_rgb[2] * rim_mix;
            let a = (glass_a * (1.0 - rim_mix) + rim_a * rim_mix) * edge_cov;
            rgba[idx] = [
                r.round().clamp(0.0, 255.0) as u8,
                g.round().clamp(0.0, 255.0) as u8,
                b.round().clamp(0.0, 255.0) as u8,
                a.round().clamp(0.0, 255.0) as u8,
            ];
        }
    }

    #[cfg(windows)]
    if let Some((_, _, rendered_spans)) = gdi_spans {
        let shadow_off = (scale.round() as i32).clamp(1, 2);
        for sp in &rendered_spans {
            let base_x = text_left as i32 + sp.x as i32;
            let base_y = text_top as i32;
            for sy in 0..sp.h {
                let py = base_y + sy as i32 + shadow_off;
                if py < 0 || py >= h as i32 {
                    continue;
                }
                let mrow = (sy * sp.w) as usize;
                let dst_row = (py as u32 * w) as usize;
                for sx in 0..sp.w {
                    let m = sp.mask[mrow + sx as usize];
                    if m == 0 {
                        continue;
                    }
                    let px = base_x + sx as i32 + shadow_off;
                    if px < 0 || px >= w as i32 {
                        continue;
                    }
                    let idx = dst_row + px as usize;
                    let clip = pill_cov[idx];
                    if clip <= 0.0 {
                        continue;
                    }
                    let sa = (f32::from(m) / 255.0) * 0.55 * clip;
                    rgba[idx] = blend_straight_over(rgba[idx], [0.0, 0.0, 0.0], sa);
                }
            }
        }
        for sp in &rendered_spans {
            let base_x = text_left as i32 + sp.x as i32;
            let base_y = text_top as i32;
            let fg = [f32::from(sp.color[0]), f32::from(sp.color[1]), f32::from(sp.color[2])];
            for sy in 0..sp.h {
                let py = base_y + sy as i32;
                if py < 0 || py >= h as i32 {
                    continue;
                }
                let mrow = (sy * sp.w) as usize;
                let dst_row = (py as u32 * w) as usize;
                for sx in 0..sp.w {
                    let m = sp.mask[mrow + sx as usize];
                    if m == 0 {
                        continue;
                    }
                    let px = base_x + sx as i32;
                    if px < 0 || px >= w as i32 {
                        continue;
                    }
                    let idx = dst_row + px as usize;
                    let clip = pill_cov[idx];
                    if clip <= 0.0 {
                        continue;
                    }
                    let sa = (f32::from(m) / 255.0) * clip;
                    rgba[idx] = blend_straight_over(rgba[idx], fg, sa);
                }
            }
        }
    }

    // VODKA's `overlay::blend` expects premultiplied RGB + separate alpha plane.
    let mut pixels = Vec::with_capacity(rgba.len());
    let mut alpha = Vec::with_capacity(rgba.len());
    for [r, g, b, a] in rgba {
        let af = f32::from(a) / 255.0;
        pixels.push([
            (f32::from(r) * af).round().clamp(0.0, 255.0) as u8,
            (f32::from(g) * af).round().clamp(0.0, 255.0) as u8,
            (f32::from(b) * af).round().clamp(0.0, 255.0) as u8,
        ]);
        alpha.push(a);
    }

    Some(Picture {
        width: w,
        height: h,
        pixels,
        alpha,
        corner: h / 2,
    })
}

pub(super) fn phone_hud_place(
    (pw, ph): (u32, u32),
    (width, height): (u32, u32),
    layout: PhoneHudLayout,
    top_bottom: u32,
) -> (u32, u32) {
    let max_x = width.saturating_sub(pw) as i64;
    let max_y = height.saturating_sub(ph) as i64;
    let base_x: i64 = match layout.anchor {
        1 | 4 => 0,
        2 | 5 => max_x,
        _ => max_x / 2,
    };
    let mut base_y: i64 = match layout.anchor {
        3 | 4 | 5 => max_y,
        _ => 0,
    };
    if layout.anchor == 0 && top_bottom > 0 {
        base_y = base_y.max(i64::from(top_bottom) + 8);
    }
    let x = (base_x + i64::from(layout.offset_x)).clamp(0, max_x) as u32;
    let y = (base_y + i64::from(layout.offset_y)).clamp(0, max_y) as u32;
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_hud_capsule_and_anchor_offset_clamping() {
        let panel = Panel {
            columns: 22,
            rows: vec![Row {
                band: Band::Plain,
                spans: vec![
                    Span { column: 0, text: "[Vice Phone]".into(), tone: Tone::Rgb([255, 46, 147]) },
                    Span { column: 12, text: "测试通知 · Hello GTA VI".into(), tone: Tone::Heading },
                ],
            }],
        };
        let pic = raster_phone_capsule(&panel, 1.0, [255, 46, 147]).expect("capsule produces picture");
        assert!(pic.width > 80 && pic.height >= 28);
        assert_eq!(pic.pixels.len(), (pic.width * pic.height) as usize);
        assert_eq!(pic.alpha.len(), (pic.width * pic.height) as usize);
        assert_eq!(pic.alpha[0], 0);
        let glass_a = pic.alpha[(4 * pic.width + pic.width / 2) as usize];
        assert!(
            (110..=195).contains(&glass_a),
            "expected translucent glass alpha in 110..=195, got {glass_a}"
        );
        if cfg!(windows) {
            assert!(
                pic.pixels
                    .iter()
                    .zip(&pic.alpha)
                    .any(|(&[r, g, b], &a)| a >= 235 && r >= 200 && g >= 200 && b >= 200),
                "expected crisp bright premultiplied text glyph pixels inside capsule"
            );
        }

        let top_center = PhoneHudLayout {
            anchor: 0,
            scale_pct: 100,
            offset_x: 0,
            offset_y: 16,
            accent_rgb: [255, 46, 147],
        };
        assert_eq!(phone_hud_place((200, 40), (1920, 1080), top_center, 0), (860, 16));

        let bottom_right_oob = PhoneHudLayout {
            anchor: 5,
            scale_pct: 100,
            offset_x: 500,
            offset_y: 500,
            accent_rgb: [255, 46, 147],
        };
        assert_eq!(phone_hud_place((200, 40), (1920, 1080), bottom_right_oob, 0), (1720, 1040));
    }
}
