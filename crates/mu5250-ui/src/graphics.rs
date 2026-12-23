//! Pure-Rust pixel-buffer renderers for scannable Wi-Fi QR codes and the 30-day
//! historical traffic area chart.
use mu5250_proto::telemetry::DailyTraffic;
use qrcode::{Color as QrColor, EcLevel, QrCode};
use slint::{Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};

pub const QR_SIZE: usize = 196;
pub const TRAFFIC_CHART_WIDTH: usize = 272;
pub const TRAFFIC_CHART_HEIGHT: usize = 192;

fn clamp_u8(v: f32) -> u8 {
    v.clamp(0.0, 255.0) as u8
}

/// Escapes special characters (`\`, `;`, `,`, `:`) per the standard ZXing Wi-Fi QR format.
pub fn escape_wifi_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | ';' | ',' | ':') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Builds the standard `WIFI:` QR payload string.
pub fn wifi_qr_payload(ssid: &str, passphrase: Option<&str>) -> String {
    let escaped_ssid = escape_wifi_field(ssid);
    match passphrase.filter(|p| !p.is_empty()) {
        Some(pass) => format!("WIFI:T:WPA;S:{escaped_ssid};P:{};;", escape_wifi_field(pass)),
        None => format!("WIFI:T:nopass;S:{escaped_ssid};;"),
    }
}

/// Renders a crisp integer-scaled black-on-white 196x196 Wi-Fi QR code with generous quiet zone.
pub fn render_wifi_qr_buffer(ssid: &str, passphrase: Option<&str>) -> SharedPixelBuffer<Rgb8Pixel> {
    let mut buffer = SharedPixelBuffer::<Rgb8Pixel>::new(QR_SIZE as u32, QR_SIZE as u32);
    let white = Rgb8Pixel::new(255, 255, 255);
    let black = Rgb8Pixel::new(11, 16, 32);
    let pixels = buffer.make_mut_slice();
    pixels.fill(white);

    if ssid.is_empty() {
        return buffer;
    }

    let payload = wifi_qr_payload(ssid, passphrase);
    let Ok(code) = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::M)
        .or_else(|_| QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::L))
    else {
        return buffer;
    };

    let modules = code.width();
    if modules == 0 {
        return buffer;
    }
    let quiet = 2usize;
    let total_mods = modules + quiet * 2;
    let scale = (QR_SIZE / total_mods).max(1);
    let drawn_px = modules * scale;
    let offset = QR_SIZE.saturating_sub(drawn_px) / 2;

    for my in 0..modules {
        for mx in 0..modules {
            if code[(mx, my)] != QrColor::Dark {
                continue;
            }
            let x0 = offset + mx * scale;
            let y0 = offset + my * scale;
            for dy in 0..scale {
                let y = y0 + dy;
                if y >= QR_SIZE {
                    break;
                }
                let row = y * QR_SIZE;
                for dx in 0..scale {
                    let x = x0 + dx;
                    if x >= QR_SIZE {
                        break;
                    }
                    pixels[row + x] = black;
                }
            }
        }
    }

    buffer
}

pub fn render_wifi_qr(ssid: &str, passphrase: Option<&str>) -> Image {
    Image::from_rgb8(render_wifi_qr_buffer(ssid, passphrase))
}

/// Renders up to the latest 30 days of total daily traffic into a smooth 272x192
/// anti-aliased area line chart with subtle reference gridlines.
pub fn render_traffic_chart_buffer(
    daily: &[DailyTraffic],
    accent: [u8; 3],
) -> SharedPixelBuffer<Rgba8Pixel> {
    let w = TRAFFIC_CHART_WIDTH;
    let h = TRAFFIC_CHART_HEIGHT;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
    let pixels = buffer.make_mut_slice();

    // Subtle horizontal reference gridlines
    for &gy in &[28usize, 78, 128, 178] {
        let row = gy * w;
        for x in 6..(w - 6) {
            pixels[row + x] = Rgba8Pixel::new(255, 255, 255, 22);
        }
    }

    let mut ordered: Vec<&DailyTraffic> = daily.iter().collect();
    ordered.sort_by(|a, b| a.date.cmp(&b.date));
    if ordered.len() > 30 {
        ordered = ordered.split_off(ordered.len() - 30);
    }

    let totals: Vec<f32> = ordered
        .iter()
        .map(|d| d.rx_bytes.saturating_add(d.tx_bytes) as f32)
        .collect();

    let left_pad = 8.0f32;
    let right_pad = 8.0f32;
    let top_pad = 16.0f32;
    let bottom_pad = 14.0f32;
    let usable_w = (w as f32 - left_pad - right_pad).max(1.0);
    let usable_h = (h as f32 - top_pad - bottom_pad).max(1.0);
    let base_y = h as f32 - bottom_pad;

    let stroke_r = ((accent[0] as u16 + 255 * 2) / 3) as f32;
    let stroke_g = ((accent[1] as u16 + 255 * 2) / 3) as f32;
    let stroke_b = ((accent[2] as u16 + 255 * 2) / 3) as f32;
    let fill_r = accent[0] as f32;
    let fill_g = accent[1] as f32;
    let fill_b = accent[2] as f32;

    if totals.is_empty() {
        // Calm subtle baseline when no daily records exist yet
        let row = (base_y as usize).min(h - 1) * w;
        for x in (left_pad as usize)..(w - right_pad as usize) {
            pixels[row + x] = Rgba8Pixel::new(accent[0], accent[1], accent[2], 96);
        }
        return buffer;
    }

    let peak = totals.iter().copied().fold(0.0f32, f32::max);
    let ceiling = if peak > 0.0 { peak * 1.14 } else { 1.0 };
    let y_of = |v: f32| -> f32 {
        let norm = (v / ceiling).clamp(0.0, 1.0);
        base_y - norm * usable_h
    };

    let mut curve_y = vec![base_y; w];
    let n = totals.len();
    for (x, cy) in curve_y.iter_mut().enumerate() {
        let fx = ((x as f32 - left_pad) / usable_w).clamp(0.0, 1.0);
        let val = if n == 1 {
            // Smooth gentle curve rising to the single recorded day
            totals[0] * (0.35 + 0.65 * (fx * std::f32::consts::FRAC_PI_2).sin())
        } else {
            let pos = fx * (n - 1) as f32;
            let i1 = (pos.floor() as usize).min(n - 2);
            let t = pos - i1 as f32;
            let p0 = totals[i1.saturating_sub(1)];
            let p1 = totals[i1];
            let p2 = totals[i1 + 1];
            let p3 = totals[(i1 + 2).min(n - 1)];
            let t2 = t * t;
            let t3 = t2 * t;
            let catmull = 0.5
                * ((2.0 * p1)
                    + (-p0 + p2) * t
                    + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
                    + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3);
            // Clamp overshoot so non-negative daily traffic never dips below zero
            catmull.clamp(0.0, ceiling)
        };
        *cy = y_of(val).clamp(top_pad * 0.5, base_y);
    }

    let x_start = left_pad as usize;
    let x_end = (w - right_pad as usize).min(w);

    for y in 0..h {
        let yf = y as f32 + 0.5;
        let row_off = y * w;
        for (x, &cy) in curve_y.iter().enumerate().take(x_end).skip(x_start) {
            let dist = yf - cy;
            let line_cov = (2.0 - dist.abs()).clamp(0.0, 1.0) * 0.96;
            let fill_cov = if dist > 0.0 && yf <= base_y {
                let frac = (1.0 - (yf - cy) / (base_y - cy).max(1.0)).clamp(0.0, 1.0);
                frac * frac * 0.40
            } else {
                0.0
            };
            let alpha = line_cov.max(fill_cov).clamp(0.0, 1.0);
            if alpha <= 0.004 {
                continue;
            }
            let mix = if alpha > 0.0 {
                (line_cov / alpha).clamp(0.0, 1.0)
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

    // Highlight latest day endpoint dot
    let end_x = (w as f32 - right_pad - 1.0).clamp(left_pad, w as f32 - 2.0);
    let end_y = curve_y[(end_x as usize).min(w - 1)];
    for y in 0..h {
        let dy = (y as f32 + 0.5) - end_y;
        if dy.abs() > 6.0 {
            continue;
        }
        let row = y * w;
        for x in 0..w {
            let dx = (x as f32 + 0.5) - end_x;
            let d = (dx * dx + dy * dy).sqrt();
            if d <= 3.6 {
                pixels[row + x] = Rgba8Pixel::new(244, 248, 255, 255);
            } else if d <= 6.0 {
                let a = ((6.0 - d) / 2.4 * 145.0).clamp(0.0, 145.0) as u8;
                let dst = pixels[row + x];
                if a > dst.a {
                    pixels[row + x] = Rgba8Pixel::new(accent[0], accent[1], accent[2], a);
                }
            }
        }
    }

    buffer
}

pub fn render_traffic_chart(daily: &[DailyTraffic], accent: [u8; 3]) -> Image {
    Image::from_rgba8(render_traffic_chart_buffer(daily, accent))
}
