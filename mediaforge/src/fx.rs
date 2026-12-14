//! Per-pixel effects on raw RGBA frames: chroma key, colour operations,
//! signal glitch and pixel sorting.

use rayon::prelude::*;

use crate::options::{parse_color, Options};

pub type Rgb = [u8; 3];

/// Small deterministic generator, so a given seed always gives the same damage.
#[derive(Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // splitmix64 spreads neighbouring seeds apart.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Rng((z ^ (z >> 31)) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
    pub fn unit(&mut self) -> f32 {
        (self.next() % 1_000_000) as f32 / 1_000_000.0
    }
}

fn ycc(c: [f32; 3]) -> [f32; 3] {
    let [r, g, b] = c;
    [
        0.299 * r + 0.587 * g + 0.114 * b,
        -0.1687 * r - 0.3313 * g + 0.5 * b,
        0.5 * r - 0.4187 * g - 0.0813 * b,
    ]
}

fn f(c: Rgb) -> [f32; 3] {
    [c[0] as f32, c[1] as f32, c[2] as f32]
}

/// Matches pixels against one colour.
///
/// Saturated targets (green screen) mostly ignore brightness, so shadows still
/// match. Neutral targets (black, white, grey) rely on brightness.
#[derive(Clone, Copy)]
pub struct Matcher {
    target: [f32; 3],
    luma_weight: f32,
    inner: f32,
    outer: f32,
}

impl Matcher {
    pub fn new(color: Rgb, tolerance: f32, softness: f32) -> Self {
        let target = ycc(f(color));
        let saturation = (target[1].powi(2) + target[2].powi(2)).sqrt();
        let t = (saturation / 60.0).clamp(0.0, 1.0);
        let inner = tolerance.clamp(0.0, 100.0) * 1.5;
        Self {
            target,
            luma_weight: 1.0 + (0.12 - 1.0) * t,
            inner,
            outer: inner + softness.clamp(0.0, 100.0) * 1.5 + 0.5,
        }
    }

    /// 1.0 = matches the colour, 0.0 = unrelated, smooth in between.
    #[inline]
    pub fn weight(&self, c: [f32; 3]) -> f32 {
        let p = ycc(c);
        let dy = p[0] - self.target[0];
        let du = p[1] - self.target[1];
        let dv = p[2] - self.target[2];
        let d = (self.luma_weight * dy * dy + du * du + dv * dv).sqrt();
        if d <= self.inner {
            1.0
        } else if d >= self.outer {
            0.0
        } else {
            let x = (self.outer - d) / (self.outer - self.inner);
            x * x * (3.0 - 2.0 * x)
        }
    }
}

fn rgb_to_hsl(c: [f32; 3]) -> [f32; 3] {
    let [r, g, b] = [c[0] / 255.0, c[1] / 255.0, c[2] / 255.0];
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d < 1e-5 {
        return [0.0, 0.0, l];
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs()).max(1e-5);
    let h = if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    [h / 6.0, s.min(1.0), l]
}

fn hsl_to_rgb([h, s, l]: [f32; 3]) -> [f32; 3] {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h.rem_euclid(1.0) * 6.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    [(r + m) * 255.0, (g + m) * 255.0, (b + m) * 255.0]
}

/// Recolour `c` so that `from` lands exactly on `to`, keeping its shading.
fn shade_map(c: [f32; 3], from: Rgb, to: Rgb) -> [f32; 3] {
    let p = rgb_to_hsl(c);
    let a = rgb_to_hsl(f(from));
    let b = rgb_to_hsl(f(to));
    let h = if a[1] < 0.05 { b[0] } else { p[0] + (b[0] - a[0]) };
    let s = if a[1] < 0.05 { b[1] } else { (p[1] * b[1] / a[1]).clamp(0.0, 1.0) };
    let (lp, la, lb) = (p[2], a[2], b[2]);
    let l = if lp <= la {
        if la < 1e-4 { lb } else { lp * lb / la }
    } else if la > 0.9999 {
        lb
    } else {
        1.0 - (1.0 - lp) * (1.0 - lb) / (1.0 - la)
    };
    hsl_to_rgb([h, s, l.clamp(0.0, 1.0)])
}

#[derive(Clone)]
enum ColorStep {
    Invert,
    InvertOnly(Matcher),
    Replace { m: Matcher, from: Rgb, to: Rgb, shade: bool },
    Swap { a: Matcher, b: Matcher, from: Rgb, to: Rgb, shade: bool },
    Duotone { dark: Rgb, light: Rgb },
}

#[derive(Clone)]
pub enum Background {
    Transparent,
    Color(Rgb),
    /// RGBA pixels already scaled to the frame size.
    Image(std::sync::Arc<Vec<u8>>),
}

#[derive(Clone)]
struct Key {
    m: Matcher,
    despill: f32,
    chroma: Option<(f32, f32)>,
}

#[derive(Clone)]
pub struct Pipeline {
    key: Option<Key>,
    color: Option<ColorStep>,
    pub background: Background,
    signal: bool,
    pixelsort: bool,
    intensity: f32,
    seed: u64,
    /// Set when the output format has no alpha channel.
    pub flatten: Option<Rgb>,
}

impl Pipeline {
    pub fn from_options(o: &Options) -> anyhow::Result<Self> {
        let key = match &o.chroma {
            Some(c) => {
                let color = parse_color(&c.color)?;
                let t = ycc(f(color));
                let len = (t[1] * t[1] + t[2] * t[2]).sqrt();
                Some(Key {
                    m: Matcher::new(color, c.tolerance, c.softness),
                    despill: c.despill.clamp(0.0, 100.0) / 100.0,
                    chroma: (len > 25.0).then(|| (t[1] / len, t[2] / len)),
                })
            }
            None => None,
        };
        let background = match &o.chroma {
            Some(c) if c.background == "color" => Background::Color(parse_color(&c.bg_color)?),
            _ => Background::Transparent,
        };
        let color = match &o.color {
            Some(c) => {
                let from = parse_color(&c.from)?;
                let to = parse_color(&c.to)?;
                let m = Matcher::new(from, c.tolerance, c.softness);
                Some(match c.mode.as_str() {
                    "invert_only" => ColorStep::InvertOnly(m),
                    "replace" => ColorStep::Replace { m, from, to, shade: c.keep_shading },
                    "swap" => ColorStep::Swap {
                        a: m,
                        b: Matcher::new(to, c.tolerance, c.softness),
                        from,
                        to,
                        shade: c.keep_shading,
                    },
                    "duotone" => ColorStep::Duotone { dark: from, light: to },
                    _ => ColorStep::Invert,
                })
            }
            None => None,
        };
        let c = o.corrupt.clone().unwrap_or_default();
        Ok(Self {
            key,
            color,
            background,
            signal: c.signal,
            pixelsort: c.pixelsort,
            intensity: c.intensity / 100.0,
            seed: c.seed,
            flatten: None,
        })
    }

    pub fn is_noop(&self) -> bool {
        self.key.is_none()
            && self.color.is_none()
            && !self.signal
            && !self.pixelsort
            && self.flatten.is_none()
    }

    pub fn apply(&self, px: &mut [u8], w: usize, h: usize, frame: u64) {
        if self.key.is_some() || self.color.is_some() {
            px.par_chunks_mut(w * 4).for_each(|row| {
                for p in row.chunks_exact_mut(4) {
                    self.pixel(p);
                }
            });
        }
        match &self.background {
            Background::Transparent => {}
            Background::Color(c) => composite_color(px, *c),
            Background::Image(img) if img.len() == px.len() => composite_image(px, img),
            Background::Image(_) => {}
        }
        if self.signal {
            signal_glitch(px, w, h, frame, self.seed, self.intensity);
        }
        if self.pixelsort {
            pixel_sort(px, w, self.intensity);
        }
        if let Some(c) = self.flatten {
            composite_color(px, c);
        }
    }

    #[inline]
    fn pixel(&self, p: &mut [u8]) {
        let original = [p[0] as f32, p[1] as f32, p[2] as f32];
        let mut c = original;
        if let Some(k) = &self.key {
            let w = k.m.weight(original);
            if w > 0.0 {
                p[3] = (p[3] as f32 * (1.0 - w)).round() as u8;
            }
            // Remove the key colour's tint that bounces onto the subject.
            if let (Some((ux, uy)), true) = (k.chroma, k.despill > 0.0) {
                let t = ycc(c);
                let along = t[1] * ux + t[2] * uy;
                if along > 0.0 && p[3] > 0 {
                    let cut = along * k.despill;
                    let cb = t[1] - ux * cut;
                    let cr = t[2] - uy * cut;
                    c = [
                        t[0] + 1.402 * cr,
                        t[0] - 0.344 * cb - 0.714 * cr,
                        t[0] + 1.772 * cb,
                    ];
                }
            }
        }
        if let Some(step) = &self.color {
            let src = c;
            match step {
                ColorStep::Invert => c = [255.0 - src[0], 255.0 - src[1], 255.0 - src[2]],
                ColorStep::InvertOnly(m) => {
                    let w = m.weight(src);
                    for i in 0..3 {
                        c[i] = src[i] + (255.0 - 2.0 * src[i]) * w;
                    }
                }
                ColorStep::Replace { m, from, to, shade } => {
                    let w = m.weight(src);
                    if w > 0.0 {
                        let new = if *shade { shade_map(src, *from, *to) } else { f(*to) };
                        for i in 0..3 {
                            c[i] = src[i] + (new[i] - src[i]) * w;
                        }
                    }
                }
                ColorStep::Swap { a, b, from, to, shade } => {
                    let (wa, wb) = (a.weight(src), b.weight(src));
                    let (w, x, y) = if wa >= wb { (wa, *from, *to) } else { (wb, *to, *from) };
                    if w > 0.0 {
                        let new = if *shade { shade_map(src, x, y) } else { f(y) };
                        for i in 0..3 {
                            c[i] = src[i] + (new[i] - src[i]) * w;
                        }
                    }
                }
                ColorStep::Duotone { dark, light } => {
                    let l = ycc(src)[0] / 255.0;
                    for i in 0..3 {
                        c[i] = dark[i] as f32 + (light[i] as f32 - dark[i] as f32) * l;
                    }
                }
            }
        }
        for i in 0..3 {
            p[i] = c[i].clamp(0.0, 255.0).round() as u8;
        }
    }
}

fn composite_color(px: &mut [u8], bg: Rgb) {
    px.par_chunks_mut(4).with_min_len(4096).for_each(|p| {
        let a = p[3] as u32;
        for i in 0..3 {
            p[i] = ((p[i] as u32 * a + bg[i] as u32 * (255 - a) + 127) / 255) as u8;
        }
        p[3] = 255;
    });
}

fn composite_image(px: &mut [u8], bg: &[u8]) {
    px.par_chunks_mut(4)
        .zip(bg.par_chunks(4))
        .with_min_len(4096)
        .for_each(|(p, b)| {
            let a = p[3] as u32;
            for i in 0..3 {
                p[i] = ((p[i] as u32 * a + b[i] as u32 * (255 - a) + 127) / 255) as u8;
            }
            p[3] = 255;
        });
}

/// Broadcast-style damage: torn slices, displaced blocks and split colour channels.
fn signal_glitch(px: &mut [u8], w: usize, h: usize, frame: u64, seed: u64, amount: f32) {
    // The pattern holds for three frames so it reads as glitching, not as noise.
    let mut rng = Rng::new(seed ^ (frame / 3).wrapping_mul(0x1000_0001));
    let stride = w * 4;

    let slices = 2 + (amount * 14.0) as usize;
    for _ in 0..slices {
        let y = rng.below(h);
        let sh = 1 + rng.below((h / 16).max(2));
        let max = ((w as f32 * amount * 0.2) as usize).max(1);
        let shift = rng.below(max * 2 + 1) as isize - max as isize;
        let shift = shift.rem_euclid(w as isize) as usize;
        for row in y..(y + sh).min(h) {
            px[row * stride..(row + 1) * stride].rotate_right(shift * 4);
        }
    }

    let blocks = (amount * 18.0) as usize;
    let source = if blocks > 0 { px.to_vec() } else { Vec::new() };
    for _ in 0..blocks {
        let bw = (8 + rng.below((w / 6).max(1))).min(w);
        let bh = (4 + rng.below((h / 12).max(1))).min(h);
        let (sx, sy) = (rng.below(w - bw + 1), rng.below(h - bh + 1));
        let (dx, dy) = (rng.below(w - bw + 1), sy.saturating_sub(rng.below(bh)));
        for row in 0..bh {
            let from = (sy + row) * stride + sx * 4;
            let to = (dy + row) * stride + dx * 4;
            px[to..to + bw * 4].copy_from_slice(&source[from..from + bw * 4]);
        }
    }

    let split = (w as f32 * amount * 0.025 * (0.5 + rng.unit())).round() as usize;
    if split > 0 {
        px.par_chunks_mut(stride).for_each(|row| {
            let src = row.to_vec();
            for x in 0..w {
                row[x * 4] = src[x.saturating_sub(split) * 4];
                row[x * 4 + 2] = src[(x + split).min(w - 1) * 4 + 2];
            }
        });
    }
}

fn luma(p: &[u8]) -> u32 {
    (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000
}

/// Sort runs of mid-brightness pixels in each row, leaving streaks.
fn pixel_sort(px: &mut [u8], w: usize, amount: f32) {
    let lo = (128.0 - amount * 120.0) as u32;
    let hi = (128.0 + amount * 120.0) as u32;
    px.par_chunks_mut(w * 4).for_each(|row| {
        let mut run: Vec<[u8; 4]> = Vec::with_capacity(w);
        let mut start = 0;
        for x in 0..=w {
            let inside = x < w && {
                let l = luma(&row[x * 4..x * 4 + 4]);
                l >= lo && l <= hi
            };
            if inside {
                if run.is_empty() {
                    start = x;
                }
                run.push([row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]]);
            } else if !run.is_empty() {
                run.sort_unstable_by_key(|p| luma(p));
                for (i, p) in run.iter().enumerate() {
                    row[(start + i) * 4..(start + i) * 4 + 4].copy_from_slice(p);
                }
                run.clear();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matcher_handles_saturated_and_neutral_keys() {
        let green = Matcher::new([0, 255, 0], 30.0, 10.0);
        assert_eq!(green.weight([0.0, 255.0, 0.0]), 1.0);
        assert!(green.weight([0.0, 190.0, 0.0]) > 0.5, "shaded green still keys");
        assert_eq!(green.weight([255.0, 0.0, 0.0]), 0.0);
        assert_eq!(green.weight([128.0, 128.0, 128.0]), 0.0);
        let white = Matcher::new([255, 255, 255], 15.0, 5.0);
        assert_eq!(white.weight([250.0, 250.0, 250.0]), 1.0);
        assert_eq!(white.weight([0.0, 0.0, 0.0]), 0.0);
        assert_eq!(white.weight([128.0, 128.0, 128.0]), 0.0);
    }

    #[test]
    fn shade_map_hits_the_target_colour() {
        for (a, b) in [([255, 0, 0], [0, 0, 255]), ([0, 177, 64], [240, 200, 20]), ([255, 255, 255], [10, 20, 30])] {
            let got = shade_map(f(a), a, b);
            for i in 0..3 {
                assert!((got[i] - b[i] as f32).abs() < 2.0, "{a:?}->{b:?} gave {got:?}");
            }
        }
    }
}
