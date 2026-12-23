//! Pre-rendered sculptural multi-lobe wallpapers with 4x4 Bayer ordered dithering
//! for banding-free 16-bit RGB565 output, plus the translucent downlink waveform curve.
use crate::{
    drm::{HEIGHT, WIDTH},
    MainWindow, Palette,
};
use slint::{Color, ComponentHandle, Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};
use std::collections::VecDeque;

pub const WALLPAPER_COUNT: usize = 5;
pub const WAVEFORM_WIDTH: usize = 296;
pub const WAVEFORM_HEIGHT: usize = 38;
pub const WAVEFORM_CAPACITY: usize = 24;

// 4x4 Bayer threshold matrix (0..15). Centered amplitude is ~±4/255, matching
// half of one 5-bit RGB565 quantization step to eliminate visible gradient banding.
const BAYER4: [[f32; 4]; 4] = [
    [0.0, 8.0, 2.0, 10.0],
    [12.0, 4.0, 14.0, 6.0],
    [3.0, 11.0, 1.0, 9.0],
    [15.0, 7.0, 13.0, 5.0],
];
const DITHER_AMPLITUDE: f32 = 8.0; // ±3.75/255 centered around 0

#[derive(Clone, Copy)]
struct Lobe {
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    cr: f32,
    cg: f32,
    cb: f32,
    hr: f32,
    hg: f32,
    hb: f32,
    alpha: f32,
    add: bool,
}

#[derive(Clone, Copy)]
struct WallpaperSpec {
    b: [[f32; 3]; 3],
    lobes: &'static [Lobe],
}

#[derive(Clone, Copy, Debug)]
pub struct WallpaperTheme {
    pub id: usize,
    #[cfg(any(test, target_os = "linux"))]
    pub label: &'static str,
    pub accent: [u8; 3],
    pub rim: [u8; 4],
    pub glass_bg: [u8; 4],
    pub glass_btn: [u8; 4],
}

const GLACIER_LOBES: &[Lobe] = &[
    Lobe {
        cx: 0.84,
        cy: 0.14,
        rx: 0.60,
        ry: 0.44,
        cr: 206.0,
        cg: 226.0,
        cb: 255.0,
        hr: 106.0,
        hg: 152.0,
        hb: 224.0,
        alpha: 0.76,
        add: false,
    },
    Lobe {
        cx: 0.12,
        cy: 0.24,
        rx: 0.54,
        ry: 0.42,
        cr: 148.0,
        cg: 194.0,
        cb: 252.0,
        hr: 68.0,
        hg: 112.0,
        hb: 196.0,
        alpha: 0.52,
        add: false,
    },
    Lobe {
        cx: 0.14,
        cy: 0.74,
        rx: 0.64,
        ry: 0.48,
        cr: 76.0,
        cg: 122.0,
        cb: 208.0,
        hr: 34.0,
        hg: 56.0,
        hb: 120.0,
        alpha: 0.72,
        add: false,
    },
    Lobe {
        cx: 0.56,
        cy: 0.48,
        rx: 0.48,
        ry: 0.36,
        cr: 222.0,
        cg: 234.0,
        cb: 252.0,
        hr: 138.0,
        hg: 168.0,
        hb: 226.0,
        alpha: 0.28,
        add: true,
    },
    Lobe {
        cx: 0.90,
        cy: 0.88,
        rx: 0.50,
        ry: 0.38,
        cr: 138.0,
        cg: 168.0,
        cb: 234.0,
        hr: 64.0,
        hg: 96.0,
        hb: 168.0,
        alpha: 0.40,
        add: false,
    },
];

const AMBER_LOBES: &[Lobe] = &[
    Lobe {
        cx: 0.78,
        cy: 0.18,
        rx: 0.58,
        ry: 0.42,
        cr: 244.0,
        cg: 186.0,
        cb: 122.0,
        hr: 188.0,
        hg: 106.0,
        hb: 52.0,
        alpha: 0.66,
        add: false,
    },
    Lobe {
        cx: 0.12,
        cy: 0.76,
        rx: 0.64,
        ry: 0.48,
        cr: 176.0,
        cg: 98.0,
        cb: 48.0,
        hr: 78.0,
        hg: 38.0,
        hb: 18.0,
        alpha: 0.64,
        add: false,
    },
    Lobe {
        cx: 0.52,
        cy: 0.46,
        rx: 0.46,
        ry: 0.36,
        cr: 255.0,
        cg: 222.0,
        cb: 178.0,
        hr: 220.0,
        hg: 152.0,
        hb: 92.0,
        alpha: 0.22,
        add: true,
    },
    Lobe {
        cx: 0.88,
        cy: 0.90,
        rx: 0.52,
        ry: 0.38,
        cr: 212.0,
        cg: 146.0,
        cb: 84.0,
        hr: 136.0,
        hg: 76.0,
        hb: 38.0,
        alpha: 0.34,
        add: false,
    },
];

const OBSIDIAN_LOBES: &[Lobe] = &[
    Lobe {
        cx: 0.82,
        cy: 0.18,
        rx: 0.54,
        ry: 0.38,
        cr: 214.0,
        cg: 218.0,
        cb: 228.0,
        hr: 128.0,
        hg: 134.0,
        hb: 148.0,
        alpha: 0.40,
        add: false,
    },
    Lobe {
        cx: 0.16,
        cy: 0.78,
        rx: 0.60,
        ry: 0.46,
        cr: 132.0,
        cg: 138.0,
        cb: 154.0,
        hr: 58.0,
        hg: 62.0,
        hb: 74.0,
        alpha: 0.38,
        add: false,
    },
    Lobe {
        cx: 0.50,
        cy: 0.42,
        rx: 0.44,
        ry: 0.34,
        cr: 240.0,
        cg: 242.0,
        cb: 248.0,
        hr: 180.0,
        hg: 184.0,
        hb: 198.0,
        alpha: 0.12,
        add: true,
    },
    Lobe {
        cx: 0.88,
        cy: 0.86,
        rx: 0.46,
        ry: 0.36,
        cr: 152.0,
        cg: 158.0,
        cb: 174.0,
        hr: 68.0,
        hg: 72.0,
        hb: 84.0,
        alpha: 0.24,
        add: false,
    },
];

const CRIMSON_LOBES: &[Lobe] = &[
    Lobe {
        cx: 0.80,
        cy: 0.18,
        rx: 0.56,
        ry: 0.40,
        cr: 238.0,
        cg: 142.0,
        cb: 138.0,
        hr: 162.0,
        hg: 54.0,
        hb: 72.0,
        alpha: 0.62,
        add: false,
    },
    Lobe {
        cx: 0.14,
        cy: 0.78,
        rx: 0.62,
        ry: 0.48,
        cr: 134.0,
        cg: 38.0,
        cb: 66.0,
        hr: 56.0,
        hg: 16.0,
        hb: 36.0,
        alpha: 0.68,
        add: false,
    },
    Lobe {
        cx: 0.52,
        cy: 0.46,
        rx: 0.46,
        ry: 0.36,
        cr: 242.0,
        cg: 168.0,
        cb: 176.0,
        hr: 178.0,
        hg: 72.0,
        hb: 92.0,
        alpha: 0.16,
        add: true,
    },
    Lobe {
        cx: 0.86,
        cy: 0.88,
        rx: 0.50,
        ry: 0.38,
        cr: 208.0,
        cg: 112.0,
        cb: 92.0,
        hr: 122.0,
        hg: 46.0,
        hb: 52.0,
        alpha: 0.34,
        add: false,
    },
];

const MIST_LOBES: &[Lobe] = &[
    Lobe {
        cx: 0.78,
        cy: 0.16,
        rx: 0.60,
        ry: 0.42,
        cr: 178.0,
        cg: 198.0,
        cb: 212.0,
        hr: 96.0,
        hg: 122.0,
        hb: 142.0,
        alpha: 0.52,
        add: false,
    },
    Lobe {
        cx: 0.16,
        cy: 0.80,
        rx: 0.64,
        ry: 0.48,
        cr: 138.0,
        cg: 152.0,
        cb: 164.0,
        hr: 62.0,
        hg: 76.0,
        hb: 88.0,
        alpha: 0.54,
        add: false,
    },
    Lobe {
        cx: 0.52,
        cy: 0.48,
        rx: 0.48,
        ry: 0.36,
        cr: 214.0,
        cg: 224.0,
        cb: 232.0,
        hr: 140.0,
        hg: 156.0,
        hb: 168.0,
        alpha: 0.16,
        add: true,
    },
    Lobe {
        cx: 0.86,
        cy: 0.84,
        rx: 0.48,
        ry: 0.36,
        cr: 148.0,
        cg: 168.0,
        cb: 178.0,
        hr: 70.0,
        hg: 88.0,
        hb: 98.0,
        alpha: 0.30,
        add: false,
    },
];

const SPECS: [WallpaperSpec; WALLPAPER_COUNT] = [
    // 0: Glacier (冰川丝绸)
    WallpaperSpec {
        b: [[12.0, 19.0, 38.0], [18.0, 32.0, 64.0], [8.0, 12.0, 24.0]],
        lobes: GLACIER_LOBES,
    },
    // 1: Amber (琥珀暮丘)
    WallpaperSpec {
        b: [[20.0, 12.0, 8.0], [38.0, 22.0, 13.0], [12.0, 7.0, 5.0]],
        lobes: AMBER_LOBES,
    },
    // 2: Obsidian (曜石月晕)
    WallpaperSpec {
        b: [[6.0, 6.0, 8.0], [20.0, 22.0, 27.0], [5.0, 5.0, 7.0]],
        lobes: OBSIDIAN_LOBES,
    },
    // 3: Crimson (极夜绯红)
    WallpaperSpec {
        b: [[18.0, 6.0, 11.0], [36.0, 12.0, 22.0], [9.0, 4.0, 7.0]],
        lobes: CRIMSON_LOBES,
    },
    // 4: Mist (晨雾云瓷)
    WallpaperSpec {
        b: [[18.0, 26.0, 34.0], [31.0, 43.0, 54.0], [14.0, 20.0, 26.0]],
        lobes: MIST_LOBES,
    },
];

pub const THEMES: [WallpaperTheme; WALLPAPER_COUNT] = [
    WallpaperTheme {
        id: 0,
        #[cfg(any(test, target_os = "linux"))]
        label: "冰川",
        accent: [132, 178, 240],
        rim: [220, 236, 255, 0x52],
        glass_bg: [22, 42, 78, 0x76],
        glass_btn: [20, 38, 70, 0x7e],
    },
    WallpaperTheme {
        id: 1,
        #[cfg(any(test, target_os = "linux"))]
        label: "暮丘",
        accent: [236, 184, 118],
        rim: [255, 232, 206, 0x4c],
        glass_bg: [46, 28, 18, 0x7a],
        glass_btn: [42, 26, 16, 0x84],
    },
    WallpaperTheme {
        id: 2,
        #[cfg(any(test, target_os = "linux"))]
        label: "月晕",
        accent: [184, 198, 224],
        rim: [236, 240, 252, 0x46],
        glass_bg: [26, 29, 38, 0x7e],
        glass_btn: [24, 27, 36, 0x86],
    },
    WallpaperTheme {
        id: 3,
        #[cfg(any(test, target_os = "linux"))]
        label: "极夜",
        accent: [238, 146, 158],
        rim: [255, 218, 224, 0x4c],
        glass_bg: [48, 18, 30, 0x7a],
        glass_btn: [44, 16, 28, 0x84],
    },
    WallpaperTheme {
        id: 4,
        #[cfg(any(test, target_os = "linux"))]
        label: "晨雾",
        accent: [158, 200, 220],
        rim: [224, 240, 248, 0x4a],
        glass_bg: [24, 38, 48, 0x78],
        glass_btn: [22, 34, 44, 0x82],
    },
];

pub fn theme(index: usize) -> WallpaperTheme {
    THEMES[index % WALLPAPER_COUNT]
}

fn clamp_u8(v: f32) -> u8 {
    v.clamp(0.0, 255.0) as u8
}

/// Renders one of the 5 sculptural multi-lobe wallpapers into an RGB8 pixel buffer
/// with 4x4 Bayer ordered dithering to prevent 16-bit RGB565 gradient banding.
pub fn render_buffer(index: usize, width: usize, height: usize) -> SharedPixelBuffer<Rgb8Pixel> {
    let spec = &SPECS[index % WALLPAPER_COUNT];
    let mut buffer = SharedPixelBuffer::<Rgb8Pixel>::new(width as u32, height as u32);
    let pixels = buffer.make_mut_slice();
    let [b0, b1, b2] = spec.b;
    let inv_w = if width > 1 {
        1.0 / (width - 1) as f32
    } else {
        0.0
    };
    let inv_h = if height > 1 {
        1.0 / (height - 1) as f32
    } else {
        0.0
    };

    for y in 0..height {
        let fy = y as f32 * inv_h;
        let bayer_row = &BAYER4[y & 3];
        let row_offset = y * width;
        for x in 0..width {
            let fx = x as f32 * inv_w;
            let t = (0.68 * fy + 0.32 * fx).clamp(0.0, 1.0);
            let (mut r, mut g, mut b) = if t < 0.5 {
                let u = t * 2.0;
                (
                    b0[0] + (b1[0] - b0[0]) * u,
                    b0[1] + (b1[1] - b0[1]) * u,
                    b0[2] + (b1[2] - b0[2]) * u,
                )
            } else {
                let u = (t - 0.5) * 2.0;
                (
                    b1[0] + (b2[0] - b1[0]) * u,
                    b1[1] + (b2[1] - b1[1]) * u,
                    b1[2] + (b2[2] - b1[2]) * u,
                )
            };

            for lb in spec.lobes {
                let dx = (fx - lb.cx) / lb.rx;
                let dy = (fy - lb.cy) / lb.ry;
                let d2 = dx * dx + dy * dy;
                if d2 >= 2.8 {
                    continue;
                }
                let weight = (-d2 * 1.45).exp();
                let core_t = (-d2 * 3.4).exp();
                let lr = lb.hr + (lb.cr - lb.hr) * core_t;
                let lg = lb.hg + (lb.cg - lb.hg) * core_t;
                let lbv = lb.hb + (lb.cb - lb.hb) * core_t;
                let a = (weight * lb.alpha).clamp(0.0, 1.0);
                if lb.add {
                    r += (255.0 - r) * (lr / 255.0) * a;
                    g += (255.0 - g) * (lg / 255.0) * a;
                    b += (255.0 - b) * (lbv / 255.0) * a;
                } else {
                    let inv_a = 1.0 - a;
                    r = r * inv_a + lr * a;
                    g = g * inv_a + lg * a;
                    b = b * inv_a + lbv * a;
                }
            }

            let dither = ((bayer_row[x & 3] + 0.5) / 16.0 - 0.5) * DITHER_AMPLITUDE;
            pixels[row_offset + x] = Rgb8Pixel::new(
                clamp_u8(r + dither + 0.5),
                clamp_u8(g + dither * 0.5 + 0.5),
                clamp_u8(b + dither + 0.5),
            );
        }
    }
    buffer
}

pub fn render_image(index: usize) -> Image {
    Image::from_rgb8(render_buffer(index, WIDTH, HEIGHT))
}

pub fn apply(ui: &MainWindow, index: usize) -> WallpaperTheme {
    let t = theme(index);
    let palette = ui.global::<Palette>();
    palette.set_accent(Color::from_rgb_u8(t.accent[0], t.accent[1], t.accent[2]));
    palette.set_glass_rim(Color::from_argb_u8(t.rim[3], t.rim[0], t.rim[1], t.rim[2]));
    palette.set_glass_bg(Color::from_argb_u8(
        t.glass_bg[3],
        t.glass_bg[0],
        t.glass_bg[1],
        t.glass_bg[2],
    ));
    palette.set_glass_btn(Color::from_argb_u8(
        t.glass_btn[3],
        t.glass_btn[0],
        t.glass_btn[1],
        t.glass_btn[2],
    ));
    ui.set_wallpaper_id(t.id as i32);
    ui.set_wallpaper(render_image(t.id));
    t
}

/// 24-sample downlink throughput ring buffer rendered as a smooth translucent
/// polyline with vertical gradient fill beneath.
#[derive(Clone, Debug, Default)]
pub struct WaveformHistory {
    samples: VecDeque<f32>,
}

impl WaveformHistory {
    pub fn push(&mut self, mbps: f32) {
        let value = if mbps.is_finite() { mbps.max(0.0) } else { 0.0 };
        if self.samples.len() >= WAVEFORM_CAPACITY {
            self.samples.pop_front();
        }
        self.samples.push_back(value);
    }

    #[cfg(any(test, target_os = "linux"))]
    pub fn clear(&mut self) {
        self.samples.clear();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    #[cfg(test)]
    pub fn samples(&self) -> Vec<f32> {
        self.samples.iter().copied().collect()
    }

    pub fn render_buffer(&self, accent: [u8; 3]) -> SharedPixelBuffer<Rgba8Pixel> {
        let w = WAVEFORM_WIDTH;
        let h = WAVEFORM_HEIGHT;
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
        let pixels = buffer.make_mut_slice();

        // Pad to WAVEFORM_CAPACITY samples so the curve always spans the full width smoothly.
        let mut pts = [0.0f32; WAVEFORM_CAPACITY];
        let count = self.samples.len();
        if count > 0 {
            let offset = WAVEFORM_CAPACITY - count;
            for (i, &v) in self.samples.iter().enumerate() {
                pts[offset + i] = v;
            }
            // Gently seed leading empty slots from the first sample when only 1..23 samples exist.
            let first = self.samples[0];
            for slot in &mut pts[..offset] {
                *slot = first * 0.35;
            }
        }

        let peak = pts.iter().copied().fold(0.0f32, f32::max);
        let ceiling = (peak * 1.18).max(10.0);
        let top_pad = 4.0f32;
        let bottom_pad = 4.0f32;
        let span_y = (h as f32 - top_pad - bottom_pad).max(1.0);

        let y_of = |v: f32| -> f32 {
            let norm = (v / ceiling).clamp(0.0, 1.0);
            (h as f32 - bottom_pad) - norm * span_y
        };

        // Precompute smooth curve Y coordinate at every horizontal pixel using Catmull-Rom spline.
        let mut curve_y = vec![h as f32 - bottom_pad; w];
        let segs = (WAVEFORM_CAPACITY - 1) as f32;
        for (x, cy) in curve_y.iter_mut().enumerate() {
            let pos = (x as f32 / (w - 1) as f32) * segs;
            let i1 = (pos.floor() as usize).min(WAVEFORM_CAPACITY - 2);
            let t = pos - i1 as f32;
            let p0 = pts[i1.saturating_sub(1)];
            let p1 = pts[i1];
            let p2 = pts[i1 + 1];
            let p3 = pts[(i1 + 2).min(WAVEFORM_CAPACITY - 1)];
            let t2 = t * t;
            let t3 = t2 * t;
            let val = 0.5
                * ((2.0 * p1)
                    + (-p0 + p2) * t
                    + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
                    + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3);
            *cy = y_of(val.max(0.0)).clamp(2.0, h as f32 - 3.0);
        }

        // Pure luminous white stroke + soft white-tinted fade beneath curve (matches reference look).
        let stroke_r = ((accent[0] as u16 + 255 * 4) / 5) as f32;
        let stroke_g = ((accent[1] as u16 + 255 * 4) / 5) as f32;
        let stroke_b = ((accent[2] as u16 + 255 * 4) / 5) as f32;
        let fill_r = ((accent[0] as u16 + 255 * 2) / 3) as f32;
        let fill_g = ((accent[1] as u16 + 255 * 2) / 3) as f32;
        let fill_b = ((accent[2] as u16 + 255 * 2) / 3) as f32;

        for y in 0..h {
            let yf = y as f32 + 0.5;
            let row_off = y * w;
            for (x, &cy) in curve_y.iter().enumerate() {
                let dist = yf - cy;
                // Horizontal edge fade for silky left/right integration
                let edge_fade = (x as f32 / 14.0)
                    .min(((w - 1 - x) as f32) / 14.0)
                    .clamp(0.0, 1.0);
                // Anti-aliased luminous stroke (~1.6px half-width)
                let line_cov = (1.65 - dist.abs()).clamp(0.0, 1.0) * 0.94;
                // Soft vertical gradient fill underneath curve fading smoothly to zero at bottom
                let fill_cov = if dist > 0.0 {
                    let frac = (1.0 - (yf - cy) / (h as f32 - cy).max(1.0)).clamp(0.0, 1.0);
                    frac * frac * 0.24
                } else {
                    0.0
                };
                let alpha = (line_cov.max(fill_cov) * edge_fade).clamp(0.0, 1.0);
                if alpha <= 0.002 {
                    continue;
                }
                let mix = if alpha > 0.0 {
                    (line_cov * edge_fade / alpha).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let r = fill_r + (stroke_r - fill_r) * mix;
                let g = fill_g + (stroke_g - fill_g) * mix;
                let b = fill_b + (stroke_b - fill_b) * mix;
                pixels[row_off + x] = Rgba8Pixel::new(
                    clamp_u8(r),
                    clamp_u8(g),
                    clamp_u8(b),
                    clamp_u8(alpha * 255.0),
                );
            }
        }
        buffer
    }

    pub fn render(&self, accent: [u8; 3]) -> Image {
        Image::from_rgba8(self.render_buffer(accent))
    }
}
