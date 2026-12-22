use std::collections::HashMap;
use std::path::Path;

use fontdue::{Font, FontSettings, Metrics};

use crate::music::MusicSnapshot;

pub const HOME_GRID_COLS: usize = 3;
pub const HOME_GRID_ROWS: usize = 4;
pub const HOME_GRID_PER_PAGE: usize = HOME_GRID_COLS * HOME_GRID_ROWS;

#[derive(Clone, Copy)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

#[derive(Clone, Debug)]
pub struct HomeAppTile {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub accent: [u8; 3],
    pub icon_path: String,
    pub connected: bool,
    pub is_music: bool,
    pub badge_count: u32,
}

#[derive(Clone, Debug)]
pub struct OverlayHints {
    pub toast: Option<String>,
    pub hold_back_progress: Option<f32>,
    pub hold_exit_uses_r3: bool,
}

struct CachedIcon {
    w: u32,
    h: u32,
    rgba: Vec<u8>,
}

pub struct PhoneRenderer {
    width: usize,
    height: usize,
    font: Option<Font>,
    glyph_cache: HashMap<(char, u16), (Metrics, Vec<u8>)>,
    icon_cache: HashMap<String, Option<CachedIcon>>,
}

impl PhoneRenderer {
    pub fn new(width: usize, height: usize) -> Self {
        let font = load_system_font();
        Self {
            width,
            height,
            font,
            glyph_cache: HashMap::new(),
            icon_cache: HashMap::new(),
        }
    }

    pub fn render_home(
        &mut self,
        buf: &mut [u8],
        tiles: &[HomeAppTile],
        focus_idx: usize,
        music: &MusicSnapshot,
        clock_str: &str,
        hints: &OverlayHints,
    ) {
        self.fill_vertical_gradient(buf, Rgba(15, 20, 34, 255), Rgba(8, 11, 20, 255));
        self.draw_status_bar(buf, clock_str, music.playing, "Phone Hub");

        // Header title
        self.draw_text(buf, 28, 72, "PHONE HUB", 26.0, Rgba(244, 247, 255, 255), 456);
        self.draw_text(
            buf,
            28,
            104,
            "方向键选择 · A/Enter 打开 · R3/H 切回原生",
            15.0,
            Rgba(148, 163, 192, 255),
            456,
        );

        // App grid (3 columns x 4 rows per page; auto-pages when > 12 tiles)
        let card_w = 146;
        let card_h = 150;
        let gap_x = 13;
        let gap_y = 14;
        let start_x = 24;
        let start_y = 148;
        let per_page = HOME_GRID_PER_PAGE;
        let page = focus_idx / per_page;
        let page_start = page * per_page;
        let total_pages = tiles.len().div_ceil(per_page).max(1);
        if total_pages > 1 {
            self.draw_text(
                buf,
                408,
                78,
                &format!("第 {}/{} 页", page + 1, total_pages),
                15.0,
                Rgba(148, 163, 192, 255),
                84,
            );
        }

        for (slot, tile) in tiles.iter().skip(page_start).take(per_page).enumerate() {
            let idx = page_start + slot;
            let col = slot % HOME_GRID_COLS;
            let row = slot / HOME_GRID_COLS;
            let x = start_x + col * (card_w + gap_x);
            let y = start_y + row * (card_h + gap_y);
            let focused = idx == focus_idx;

            let bg = if focused {
                Rgba(34, 46, 72, 245)
            } else {
                Rgba(21, 28, 44, 225)
            };
            self.fill_rounded_rect(buf, x, y, card_w, card_h, 20, bg);
            if focused {
                self.stroke_rounded_rect(
                    buf,
                    x,
                    y,
                    card_w,
                    card_h,
                    20,
                    3,
                    Rgba(tile.accent[0], tile.accent[1], tile.accent[2], 255),
                );
            } else {
                self.stroke_rounded_rect(buf, x, y, card_w, card_h, 20, 1, Rgba(55, 68, 95, 160));
            }

            // App icon box (horizontally centered)
            let icon_sz = 64;
            let icon_x = x + (card_w - icon_sz) / 2;
            let icon_y = y + 18;
            self.fill_rounded_rect(
                buf,
                icon_x,
                icon_y,
                icon_sz,
                icon_sz,
                16,
                Rgba(tile.accent[0], tile.accent[1], tile.accent[2], 255),
            );

            if !tile.icon_path.is_empty() {
                self.draw_icon_file(buf, &tile.icon_path, icon_x + 4, icon_y + 4, icon_sz - 8, icon_sz - 8);
            } else {
                let badge = if tile.is_music {
                    "♪"
                } else {
                    tile.name.chars().next().map(|_| "APP").unwrap_or("APP")
                };
                let label = if tile.is_music {
                    "♪".to_string()
                } else {
                    tile.name.chars().next().map(|c| c.to_string()).unwrap_or_else(|| badge.to_string())
                };
                self.draw_text_centered(buf, icon_x, icon_y + 15, &label, 30.0, Rgba(255, 255, 255, 255), icon_sz);
            }

            // Status dot or unread notification badge
            if tile.badge_count > 0 {
                let bx = x + card_w - 34;
                let by = y + 10;
                self.fill_rounded_rect(buf, bx, by, 26, 20, 10, Rgba(239, 68, 68, 255));
                let badge_txt = if tile.badge_count > 99 {
                    "99+".to_string()
                } else {
                    tile.badge_count.to_string()
                };
                self.draw_text_centered(buf, bx, by + 2, &badge_txt, 12.0, Rgba(255, 255, 255, 255), 26);
            } else if (tile.is_music && music.playing) || (!tile.is_music && tile.connected) {
                self.fill_circle(buf, x + card_w - 16, y + 18, 5, Rgba(34, 215, 110, 255));
            }

            self.draw_text_centered(
                buf,
                x + 8,
                y + 94,
                &tile.name,
                18.0,
                Rgba(248, 250, 255, 255),
                card_w - 16,
            );
            let sub = if tile.is_music {
                if music.playing {
                    "正在后台播放"
                } else {
                    "本地后台播放"
                }
            } else if tile.connected {
                "插件已连接"
            } else if !tile.subtitle.is_empty() {
                tile.subtitle.as_str()
            } else {
                "插件应用"
            };
            self.draw_text_centered(
                buf,
                x + 8,
                y + 120,
                sub,
                13.0,
                Rgba(156, 170, 198, 255),
                card_w - 16,
            );
        }

        // Bottom mini music bar
        let bar_y = 824;
        self.fill_rounded_rect(buf, 24, bar_y, 464, 118, 22, Rgba(20, 28, 44, 240));
        self.stroke_rounded_rect(buf, 24, bar_y, 464, 118, 22, 1, Rgba(60, 82, 115, 180));
        self.fill_rounded_rect(buf, 42, bar_y + 22, 54, 54, 14, Rgba(30, 215, 96, 255));
        self.draw_text(buf, 58, bar_y + 32, "♪", 30.0, Rgba(10, 20, 14, 255), 32);

        let status_prefix = if music.playing { "正在播放 · " } else { "本地音乐 · " };
        self.draw_text(
            buf,
            110,
            bar_y + 20,
            &format!("{}{}", status_prefix, music.title),
            19.0,
            Rgba(245, 248, 255, 255),
            358,
        );
        self.draw_text(
            buf,
            110,
            bar_y + 48,
            &format!("{} · 音量 {}% · {} 首", music.artist, music.volume, music.track_count),
            15.0,
            Rgba(150, 165, 195, 255),
            358,
        );

        // Mini progress bar
        let prog = match music.duration_secs {
            Some(d) if d > 0.1 => (music.elapsed_secs / d).clamp(0.0, 1.0),
            _ => 0.0,
        };
        self.fill_rounded_rect(buf, 42, bar_y + 92, 428, 7, 3, Rgba(42, 54, 78, 255));
        let fill_w = (428.0 * prog) as usize;
        if fill_w > 4 {
            self.fill_rounded_rect(buf, 42, bar_y + 92, fill_w, 7, 3, Rgba(30, 215, 96, 255));
        }

        // Bottom footer
        self.draw_text(
            buf,
            28,
            966,
            "X 播放/暂停 · Y 下一首 · B 收起手机(保留Hub)",
            15.0,
            Rgba(130, 145, 175, 255),
            456,
        );

        self.draw_overlays(buf, hints);
    }

    pub fn render_music(
        &mut self,
        buf: &mut [u8],
        music: &MusicSnapshot,
        clock_str: &str,
        hints: &OverlayHints,
    ) {
        self.fill_vertical_gradient(buf, Rgba(12, 28, 24, 255), Rgba(8, 12, 20, 255));
        self.draw_status_bar(buf, clock_str, music.playing, "音乐");

        // Now playing card
        self.fill_rounded_rect(buf, 24, 66, 464, 178, 22, Rgba(20, 34, 34, 240));
        self.stroke_rounded_rect(buf, 24, 66, 464, 178, 22, 1, Rgba(46, 130, 88, 180));

        let mode_label = match music.mode.as_str() {
            "list" => "列表循环",
            "single" => "单曲循环",
            _ => "随机播放",
        };
        let state_label = if music.playing { "播放中" } else { "已暂停" };
        self.draw_text(buf, 42, 84, &music.title, 24.0, Rgba(248, 252, 255, 255), 428);
        self.draw_text(
            buf,
            42,
            118,
            &format!("{}  ·  {}", music.artist, state_label),
            16.0,
            Rgba(158, 212, 180, 255),
            428,
        );
        self.draw_text(
            buf,
            42,
            148,
            &format!("模式: {} (X)   音量: {}% (Y)", mode_label, music.volume),
            16.0,
            Rgba(180, 198, 220, 255),
            428,
        );

        // Progress bar + time
        let prog = match music.duration_secs {
            Some(d) if d > 0.1 => (music.elapsed_secs / d).clamp(0.0, 1.0),
            _ => 0.0,
        };
        self.fill_rounded_rect(buf, 42, 188, 428, 8, 4, Rgba(38, 56, 54, 255));
        let fill_w = (428.0 * prog) as usize;
        if fill_w > 4 {
            self.fill_rounded_rect(buf, 42, 188, fill_w, 8, 4, Rgba(30, 215, 96, 255));
        }
        let dur_str = music.duration_secs.map(fmt_time).unwrap_or_else(|| "--:--".into());
        self.draw_text(buf, 42, 206, &fmt_time(music.elapsed_secs), 15.0, Rgba(155, 175, 190, 255), 120);
        self.draw_text(buf, 412, 206, &dur_str, 15.0, Rgba(155, 175, 190, 255), 80);

        // Lyrics box
        self.fill_rounded_rect(buf, 24, 260, 464, 156, 20, Rgba(15, 22, 32, 235));
        self.stroke_rounded_rect(buf, 24, 260, 464, 156, 20, 1, Rgba(48, 66, 90, 160));
        if music.lyrics.is_empty() {
            self.draw_text(
                buf,
                168,
                326,
                "暂无 .lrc 同步歌词",
                17.0,
                Rgba(120, 138, 165, 255),
                240,
            );
        } else {
            let cur = music.current_lyric_idx.unwrap_or(0);
            let start = cur.saturating_sub(1);
            for slot in 0..4 {
                let idx = start + slot;
                if let Some(line) = music.lyrics.get(idx) {
                    let is_cur = Some(idx) == music.current_lyric_idx;
                    let color = if is_cur {
                        Rgba(82, 245, 145, 255)
                    } else {
                        Rgba(145, 160, 184, 230)
                    };
                    let size = if is_cur { 19.0 } else { 16.0 };
                    self.draw_text(buf, 42, 276 + slot * 34, &line.text, size, color, 428);
                }
            }
        }

        // Track list
        self.draw_text(
            buf,
            28,
            432,
            &format!("曲库列表 ({} 首)", music.track_count),
            17.0,
            Rgba(175, 192, 215, 255),
            456,
        );

        let list_y = 464;
        let row_h = 56;
        let visible_rows = 8usize;
        if music.tracks.is_empty() {
            self.fill_rounded_rect(buf, 24, list_y, 464, 120, 18, Rgba(18, 24, 36, 230));
            self.draw_text(
                buf,
                42,
                list_y + 30,
                "目录内未找到音频文件",
                18.0,
                Rgba(230, 190, 110, 255),
                420,
            );
            self.draw_text(
                buf,
                42,
                list_y + 64,
                &format!("当前目录: {}", music.folder),
                15.0,
                Rgba(140, 155, 180, 255),
                420,
            );
        } else {
            let max_start = music.tracks.len().saturating_sub(visible_rows);
            let win_start = music.focus_idx.saturating_sub(visible_rows / 2).min(max_start);
            for slot in 0..visible_rows {
                let idx = win_start + slot;
                let Some(track) = music.tracks.get(idx) else { break };
                let y = list_y + slot * (row_h + 6);
                let focused = idx == music.focus_idx;
                let playing = music.playing_idx == Some(idx);

                let bg = if focused {
                    Rgba(34, 62, 52, 245)
                } else {
                    Rgba(18, 24, 36, 220)
                };
                self.fill_rounded_rect(buf, 24, y, 464, row_h, 14, bg);
                if focused {
                    self.stroke_rounded_rect(buf, 24, y, 464, row_h, 14, 2, Rgba(30, 215, 96, 255));
                }
                let prefix = if playing { "▶ " } else { "" };
                let title_color = if playing {
                    Rgba(82, 245, 145, 255)
                } else {
                    Rgba(240, 245, 255, 255)
                };
                self.draw_text(
                    buf,
                    40,
                    y + 9,
                    &format!("{}{}", prefix, track.title),
                    17.0,
                    title_color,
                    430,
                );
                self.draw_text(buf, 40, y + 32, &track.artist, 14.0, Rgba(138, 154, 180, 255), 430);
            }
        }

        self.draw_text(
            buf,
            28,
            970,
            "上下选歌 · 左右切歌 · A 播放/暂停 · B 返回桌面",
            15.0,
            Rgba(135, 155, 180, 255),
            456,
        );
        self.draw_overlays(buf, hints);
    }

    pub fn render_plugin_loading(
        &mut self,
        buf: &mut [u8],
        app_name: &str,
        status_line: &str,
        accent: [u8; 3],
        clock_str: &str,
        hints: &OverlayHints,
    ) {
        self.fill_vertical_gradient(buf, Rgba(14, 18, 30, 255), Rgba(8, 10, 18, 255));
        self.draw_status_bar(buf, clock_str, false, app_name);

        self.fill_rounded_rect(buf, 196, 330, 120, 120, 28, Rgba(accent[0], accent[1], accent[2], 255));
        let glyph = app_name.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "P".into());
        self.draw_text(buf, 234, 362, &glyph, 50.0, Rgba(255, 255, 255, 255), 60);

        self.draw_text(buf, 40, 486, app_name, 28.0, Rgba(248, 250, 255, 255), 432);
        self.draw_text(buf, 40, 532, status_line, 18.0, Rgba(160, 178, 210, 255), 432);
        self.draw_text(
            buf,
            40,
            920,
            "长按 B / Backspace 可随时强制返回主界面",
            16.0,
            Rgba(145, 160, 190, 255),
            432,
        );

        self.draw_overlays(buf, hints);
    }

    pub fn draw_overlays(&mut self, buf: &mut [u8], hints: &OverlayHints) {
        if let Some(progress) = hints.hold_back_progress {
            let y = 18;
            self.fill_rounded_rect(buf, 46, y, 420, 44, 14, Rgba(20, 12, 16, 232));
            self.stroke_rounded_rect(buf, 46, y, 420, 44, 14, 2, Rgba(245, 92, 92, 240));
            let fill_w = (396.0 * progress.clamp(0.0, 1.0)) as usize;
            if fill_w > 4 {
                self.fill_rounded_rect(buf, 58, y + 32, fill_w, 6, 3, Rgba(245, 92, 92, 255));
            }
            let hold_msg = if hints.hold_exit_uses_r3 {
                "继续按住 R3 / H 返回 Phone Hub..."
            } else {
                "继续按住 B / Backspace 返回 Phone Hub..."
            };
            self.draw_text(
                buf,
                64,
                y + 8,
                hold_msg,
                15.0,
                Rgba(255, 230, 230, 255),
                388,
            );
        } else if let Some(toast) = hints.toast.as_deref() {
            let y = 20;
            self.fill_rounded_rect(buf, 56, y, 400, 42, 21, Rgba(18, 24, 38, 232));
            self.stroke_rounded_rect(buf, 56, y, 400, 42, 21, 1, Rgba(110, 138, 185, 210));
            self.draw_text(buf, 76, y + 11, toast, 16.0, Rgba(246, 250, 255, 255), 360);
        }
    }

    fn draw_status_bar(&mut self, buf: &mut [u8], clock_str: &str, music_playing: bool, right_label: &str) {
        self.fill_rect(buf, 0, 0, self.width, 46, Rgba(10, 14, 24, 210));
        self.draw_text(buf, 24, 13, clock_str, 18.0, Rgba(240, 244, 255, 255), 100);
        if music_playing {
            self.fill_circle(buf, 114, 23, 5, Rgba(30, 215, 96, 255));
            self.draw_text(buf, 126, 14, "♪", 16.0, Rgba(120, 240, 165, 255), 24);
        }
        self.draw_text(buf, 340, 14, right_label, 16.0, Rgba(165, 180, 208, 255), 150);
    }

    fn fill_vertical_gradient(&self, buf: &mut [u8], top: Rgba, bottom: Rgba) {
        let h = self.height.max(1) as f32;
        for y in 0..self.height {
            let t = y as f32 / h;
            let r = lerp_u8(top.0, bottom.0, t);
            let g = lerp_u8(top.1, bottom.1, t);
            let b = lerp_u8(top.2, bottom.2, t);
            let row = y * self.width * 4;
            for x in 0..self.width {
                let i = row + x * 4;
                buf[i] = b;
                buf[i + 1] = g;
                buf[i + 2] = r;
                buf[i + 3] = 255;
            }
        }
    }

    fn fill_rect(&self, buf: &mut [u8], x: usize, y: usize, w: usize, h: usize, c: Rgba) {
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for py in y..y1 {
            for px in x..x1 {
                blend_px(buf, self.width, px, py, c);
            }
        }
    }

    fn fill_rounded_rect(&self, buf: &mut [u8], x: usize, y: usize, w: usize, h: usize, radius: usize, c: Rgba) {
        let r = radius.min(w / 2).min(h / 2) as isize;
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for py in y..y1 {
            for px in x..x1 {
                let lx = (px - x) as isize;
                let ly = (py - y) as isize;
                let wi = w as isize;
                let hi = h as isize;
                let dx = if lx < r {
                    r - lx
                } else if lx >= wi - r {
                    lx - (wi - r - 1)
                } else {
                    0
                };
                let dy = if ly < r {
                    r - ly
                } else if ly >= hi - r {
                    ly - (hi - r - 1)
                } else {
                    0
                };
                if dx * dx + dy * dy <= r * r {
                    blend_px(buf, self.width, px, py, c);
                }
            }
        }
    }

    fn stroke_rounded_rect(
        &self,
        buf: &mut [u8],
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        radius: usize,
        thickness: usize,
        c: Rgba,
    ) {
        let r = radius.min(w / 2).min(h / 2) as isize;
        let t = thickness.max(1) as isize;
        let r_in = (r - t).max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for py in y..y1 {
            for px in x..x1 {
                let lx = (px - x) as isize;
                let ly = (py - y) as isize;
                let wi = w as isize;
                let hi = h as isize;
                let dx = if lx < r {
                    r - lx
                } else if lx >= wi - r {
                    lx - (wi - r - 1)
                } else {
                    0
                };
                let dy = if ly < r {
                    r - ly
                } else if ly >= hi - r {
                    ly - (hi - r - 1)
                } else {
                    0
                };
                let d2 = dx * dx + dy * dy;
                let in_outer = d2 <= r * r;
                let in_inner = lx >= t
                    && lx < wi - t
                    && ly >= t
                    && ly < hi - t
                    && (dx == 0 || dy == 0 || d2 <= r_in * r_in);
                if in_outer && !in_inner {
                    blend_px(buf, self.width, px, py, c);
                }
            }
        }
    }

    fn fill_circle(&self, buf: &mut [u8], cx: usize, cy: usize, r: usize, c: Rgba) {
        let ri = r as isize;
        let y0 = cy.saturating_sub(r);
        let y1 = (cy + r + 1).min(self.height);
        let x0 = cx.saturating_sub(r);
        let x1 = (cx + r + 1).min(self.width);
        for py in y0..y1 {
            for px in x0..x1 {
                let dx = px as isize - cx as isize;
                let dy = py as isize - cy as isize;
                if dx * dx + dy * dy <= ri * ri {
                    blend_px(buf, self.width, px, py, c);
                }
            }
        }
    }

    fn draw_icon_file(&mut self, buf: &mut [u8], path: &str, x: usize, y: usize, w: usize, h: usize) {
        if !self.icon_cache.contains_key(path) {
            let loaded = load_icon_resized(path, w as u32, h as u32);
            self.icon_cache.insert(path.to_string(), loaded);
        }
        let Some(Some(icon)) = self.icon_cache.get(path) else { return };
        for py in 0..(icon.h as usize).min(h) {
            for px in 0..(icon.w as usize).min(w) {
                let dx = x + px;
                let dy = y + py;
                if dx >= self.width || dy >= self.height {
                    continue;
                }
                let si = (py * icon.w as usize + px) * 4;
                let c = Rgba(icon.rgba[si], icon.rgba[si + 1], icon.rgba[si + 2], icon.rgba[si + 3]);
                blend_px(buf, self.width, dx, dy, c);
            }
        }
    }

    fn measure_clamped_text_width(&mut self, text: &str, size: f32, max_width: usize) -> usize {
        let Some(font) = self.font.as_ref() else { return 0 };
        let size_key = (size * 10.0) as u16;
        let mut cursor_x = 0.0f32;
        let max_x = max_width as f32;
        for ch in text.chars() {
            if ch == '\n' || ch == '\r' {
                continue;
            }
            let entry = self
                .glyph_cache
                .entry((ch, size_key))
                .or_insert_with(|| font.rasterize(ch, size));
            let adv = entry.0.advance_width;
            if cursor_x + adv > max_x {
                break;
            }
            cursor_x += adv;
        }
        (cursor_x.round() as usize).min(max_width)
    }

    fn draw_text_centered(
        &mut self,
        buf: &mut [u8],
        x: usize,
        y: usize,
        text: &str,
        size: f32,
        color: Rgba,
        box_width: usize,
    ) {
        let text_w = self.measure_clamped_text_width(text, size, box_width);
        let offset = box_width.saturating_sub(text_w) / 2;
        self.draw_text(buf, x + offset, y, text, size, color, box_width.saturating_sub(offset));
    }

    fn draw_text(
        &mut self,
        buf: &mut [u8],
        x: usize,
        y: usize,
        text: &str,
        size: f32,
        color: Rgba,
        max_width: usize,
    ) {
        let Some(font) = self.font.as_ref() else { return };
        let size_key = (size * 10.0) as u16;
        let baseline = y as isize + (size * 0.82) as isize;
        let mut cursor_x = x as f32;
        let max_x = (x + max_width) as f32;

        for ch in text.chars() {
            if ch == '\n' || ch == '\r' {
                continue;
            }
            let entry = self
                .glyph_cache
                .entry((ch, size_key))
                .or_insert_with(|| font.rasterize(ch, size));
            let metrics = entry.0;
            if cursor_x + metrics.advance_width > max_x {
                break;
            }
            let gx = cursor_x.round() as isize + metrics.xmin as isize;
            let gy = baseline - metrics.height as isize - metrics.ymin as isize;

            for row in 0..metrics.height {
                let py = gy + row as isize;
                if py < 0 || py >= self.height as isize {
                    continue;
                }
                for col in 0..metrics.width {
                    let px = gx + col as isize;
                    if px < 0 || px >= self.width as isize {
                        continue;
                    }
                    let cov = entry.1[row * metrics.width + col];
                    if cov == 0 {
                        continue;
                    }
                    let alpha = ((cov as u32 * color.3 as u32) / 255) as u8;
                    blend_px(buf, self.width, px as usize, py as usize, Rgba(color.0, color.1, color.2, alpha));
                }
            }
            cursor_x += metrics.advance_width;
        }
    }
}

fn blend_px(buf: &mut [u8], width: usize, x: usize, y: usize, c: Rgba) {
    if c.3 == 0 {
        return;
    }
    let i = (y * width + x) * 4;
    if c.3 == 255 {
        buf[i] = c.2;
        buf[i + 1] = c.1;
        buf[i + 2] = c.0;
        buf[i + 3] = 255;
        return;
    }
    let a = c.3 as u32;
    let inv = 255 - a;
    buf[i] = ((c.2 as u32 * a + buf[i] as u32 * inv) / 255) as u8;
    buf[i + 1] = ((c.1 as u32 * a + buf[i + 1] as u32 * inv) / 255) as u8;
    buf[i + 2] = ((c.0 as u32 * a + buf[i + 2] as u32 * inv) / 255) as u8;
    buf[i + 3] = 255;
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t).clamp(0.0, 255.0) as u8
}

fn load_system_font() -> Option<Font> {
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhbd.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ];
    for p in candidates {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(font) = Font::from_bytes(bytes, FontSettings::default()) {
                return Some(font);
            }
        }
    }
    None
}

fn load_icon_resized(path: &str, w: u32, h: u32) -> Option<CachedIcon> {
    if !Path::new(path).exists() {
        return None;
    }
    let img = image::open(path).ok()?;
    let resized = img.resize_exact(w, h, image::imageops::FilterType::Lanczos3).to_rgba8();
    Some(CachedIcon {
        w,
        h,
        rgba: resized.into_raw(),
    })
}

pub fn parse_hex_color(hex: &str, fallback: [u8; 3]) -> [u8; 3] {
    let s = hex.trim().trim_start_matches('#');
    if s.len() != 6 {
        return fallback;
    }
    let Ok(r) = u8::from_str_radix(&s[0..2], 16) else { return fallback };
    let Ok(g) = u8::from_str_radix(&s[2..4], 16) else { return fallback };
    let Ok(b) = u8::from_str_radix(&s[4..6], 16) else { return fallback };
    [r, g, b]
}

fn fmt_time(sec: f64) -> String {
    if !sec.is_finite() || sec < 0.0 {
        return "00:00".into();
    }
    let s = sec as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}
