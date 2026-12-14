//! Job options sent by the browser. Every number is clamped before use and every
//! colour is parsed to bytes, so nothing free-form reaches an FFmpeg filter.

use anyhow::{bail, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Output extension ("mp4", "png", "mp3"), "same", or "frames" (PNG zip).
    pub output: String,
    pub trim: Option<Trim>,
    pub resize: Option<Resize>,
    pub fps: Option<f64>,
    pub compress: Option<Compress>,
    pub chroma: Option<Chroma>,
    pub color: Option<ColorOp>,
    pub corrupt: Option<Corrupt>,
    /// Which moment to grab when a video becomes a single image.
    pub time: f64,
    pub mute: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Trim {
    pub start: f64,
    pub end: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Resize {
    pub width: u32,
    pub height: u32,
    pub percent: f64,
    /// "fit" | "stretch" | "crop" | "pad"
    pub mode: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Compress {
    pub quality: u32,
    pub target_mb: f64,
}

impl Default for Compress {
    fn default() -> Self {
        Self { quality: 70, target_mb: 0.0 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Chroma {
    pub color: String,
    pub tolerance: f32,
    pub softness: f32,
    pub despill: f32,
    /// "transparent" | "color" | "image"
    pub background: String,
    pub bg_color: String,
}

impl Default for Chroma {
    fn default() -> Self {
        Self {
            color: "#00ff00".into(),
            tolerance: 30.0,
            softness: 10.0,
            despill: 50.0,
            background: "transparent".into(),
            bg_color: "#000000".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ColorOp {
    /// "invert" | "invert_only" | "replace" | "swap" | "duotone"
    pub mode: String,
    pub from: String,
    pub to: String,
    pub tolerance: f32,
    pub softness: f32,
    pub keep_shading: bool,
}

impl Default for ColorOp {
    fn default() -> Self {
        Self {
            mode: "invert".into(),
            from: "#ff0000".into(),
            to: "#0000ff".into(),
            tolerance: 30.0,
            softness: 15.0,
            keep_shading: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Corrupt {
    pub datamosh: bool,
    pub bitstream: bool,
    pub signal: bool,
    pub pixelsort: bool,
    pub audio: bool,
    pub intensity: f32,
    pub seed: u64,
}

impl Default for Corrupt {
    fn default() -> Self {
        Self {
            datamosh: false,
            bitstream: false,
            signal: false,
            pixelsort: false,
            audio: false,
            intensity: 40.0,
            seed: 1,
        }
    }
}

pub fn parse_color(s: &str) -> Result<[u8; 3]> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("\"{s}\" is not a colour. Use the form #rrggbb.");
    }
    let n = u32::from_str_radix(h, 16)?;
    Ok([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

fn finite(v: f64, lo: f64, hi: f64) -> f64 {
    if v.is_finite() { v.clamp(lo, hi) } else { lo }
}

impl Options {
    pub fn sanitize(mut self) -> Result<Self> {
        self.output = self.output.trim().trim_start_matches('.').to_ascii_lowercase();
        if self.output.is_empty() {
            self.output = "same".into();
        }
        if self.output.len() > 8 || !self.output.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("Output format must be a short file extension such as mp4 or png.");
        }
        self.time = finite(self.time, 0.0, 1e7);
        if let Some(t) = &mut self.trim {
            t.start = finite(t.start, 0.0, 1e7);
            t.end = finite(t.end, 0.0, 1e7);
            if t.end > 0.0 && t.end <= t.start {
                bail!("Trim end must be after trim start.");
            }
        }
        if let Some(r) = &mut self.resize {
            r.width = r.width.min(8192);
            r.height = r.height.min(8192);
            r.percent = finite(r.percent, 0.0, 800.0);
        }
        if let Some(f) = self.fps {
            self.fps = (f.is_finite() && f > 0.0).then(|| f.clamp(1.0, 120.0));
        }
        if let Some(c) = &mut self.compress {
            c.quality = c.quality.clamp(1, 100);
            c.target_mb = finite(c.target_mb, 0.0, 100_000.0);
        }
        if let Some(c) = &self.chroma {
            parse_color(&c.color)?;
            parse_color(&c.bg_color)?;
        }
        if let Some(c) = &self.color {
            parse_color(&c.from)?;
            parse_color(&c.to)?;
        }
        if let Some(c) = &mut self.corrupt {
            c.intensity = if c.intensity.is_finite() { c.intensity.clamp(1.0, 100.0) } else { 40.0 };
        }
        Ok(self)
    }
}
