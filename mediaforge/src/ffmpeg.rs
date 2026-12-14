//! Thin wrappers around the ffmpeg / ffprobe executables.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::Value;

pub fn ffmpeg_bin() -> String {
    std::env::var("FFMPEG").unwrap_or_else(|_| "ffmpeg".into())
}

fn ffprobe_bin() -> String {
    std::env::var("FFPROBE").unwrap_or_else(|_| "ffprobe".into())
}

/// FFMPEG_THREADS caps each codec's threads. On small cloud machines FFmpeg
/// sees every host core and would otherwise use far more memory than it has.
fn threads() -> Option<String> {
    std::env::var("FFMPEG_THREADS").ok().filter(|v| v.parse::<u32>().is_ok_and(|n| n > 0))
}

/// Call just before adding an output path.
pub fn limit_threads(cmd: &mut Command) {
    if let Some(n) = threads() {
        cmd.args(["-threads", &n]);
    }
}

/// A base ffmpeg command: quiet, overwriting, never reading the terminal.
pub fn command() -> Command {
    let mut c = Command::new(ffmpeg_bin());
    c.args(["-hide_banner", "-nostdin", "-y", "-loglevel", "error"]);
    if let Some(n) = threads() {
        c.args(["-filter_threads", &n, "-filter_complex_threads", &n]);
    }
    c
}

/// Input arguments that stop a crafted file from pulling in network resources.
pub fn input(cmd: &mut Command, path: &Path) {
    limit_threads(cmd);
    cmd.args(["-protocol_whitelist", "file,pipe"]).arg("-i").arg(path);
}

/// Collects the last few kilobytes of stderr so failures can be explained.
pub fn drain_stderr(err: ChildStderr) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut tail: Vec<u8> = Vec::new();
        let mut err = err;
        let mut buf = [0u8; 4096];
        while let Ok(n) = err.read(&mut buf) {
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 16_384 {
                tail.drain(..tail.len() - 8_192);
            }
        }
        let text = String::from_utf8_lossy(&tail);
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(6)..].join("\n")
    })
}

pub struct KillOnDrop(pub Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Run ffmpeg to completion, reporting seconds of output produced.
pub fn run(mut cmd: Command, cancel: &AtomicBool, mut on_time: impl FnMut(f64)) -> Result<()> {
    cmd.args(["-progress", "pipe:1", "-nostats"]);
    // Options placed after the output file are still honoured as global options.
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = KillOnDrop(cmd.spawn().context("Could not start ffmpeg. Is it installed and on PATH?")?);
    let errors = drain_stderr(child.0.stderr.take().context("no stderr")?);
    let out = BufReader::new(child.0.stdout.take().context("no stdout")?);
    for line in out.lines() {
        if cancel.load(Ordering::Relaxed) {
            bail!("Cancelled.");
        }
        let line = line?;
        if let Some(us) = line.strip_prefix("out_time_us=") {
            if let Ok(us) = us.trim().parse::<f64>() {
                on_time(us / 1e6);
            }
        }
    }
    let status = child.0.wait()?;
    let log = errors.join().unwrap_or_default();
    if !status.success() {
        bail!("FFmpeg could not finish this step.\n{log}");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Image,
    /// Anything with more than one picture: video files and animated GIF/APNG.
    Video,
    Audio,
}

#[derive(Debug, Clone, Serialize)]
pub struct Media {
    #[serde(skip)]
    pub path: PathBuf,
    pub ext: String,
    pub kind: Kind,
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    pub fps: f64,
    pub has_audio: bool,
    pub has_alpha: bool,
    pub size: u64,
    pub codec: String,
    pub color_space: String,
    pub channels: u32,
    pub sample_rate: u32,
    /// Extra decoder arguments (needed to keep alpha in VP8/VP9 video).
    #[serde(skip)]
    pub decoder: Vec<String>,
}

fn ratio(s: Option<&str>) -> f64 {
    let Some(s) = s else { return 0.0 };
    let mut it = s.split(['/', ':']);
    let a: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let b: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(1.0);
    if b == 0.0 { 0.0 } else { a / b }
}

fn num(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0.0)
}

pub fn probe(path: &Path, ext: &str) -> Result<Media> {
    let out = Command::new(ffprobe_bin())
        .args(["-v", "error", "-protocol_whitelist", "file", "-count_packets"])
        .args(["-show_streams", "-show_format", "-of", "json"])
        .arg(path)
        .output()
        .context("Could not start ffprobe. Is FFmpeg installed and on PATH?")?;
    let unreadable = "This file could not be read as an image, video or audio file.";
    if !out.status.success() {
        bail!(unreadable);
    }
    let json: Value = serde_json::from_slice(&out.stdout)?;
    let format = json["format"]["format_name"].as_str().unwrap_or("").to_string();
    if ["hls", "dash", "concat", "applehttp", "imf", "webm_dash_manifest"]
        .iter()
        .any(|f| format.split(',').any(|x| x == *f))
    {
        bail!("Playlist and manifest files are not accepted. Upload the media file itself.");
    }
    let streams = json["streams"].as_array().cloned().unwrap_or_default();
    let video = streams.iter().find(|s| {
        s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64() != Some(1)
    });
    let audio = streams.iter().find(|s| s["codec_type"] == "audio");
    if video.is_none() && audio.is_none() {
        bail!(unreadable);
    }

    let mut duration = num(&json["format"]["duration"]);
    let mut m = Media {
        path: path.to_path_buf(),
        ext: ext.to_string(),
        kind: Kind::Audio,
        width: 0,
        height: 0,
        duration,
        fps: 0.0,
        has_audio: audio.is_some(),
        has_alpha: false,
        size: std::fs::metadata(path)?.len(),
        codec: audio
            .and_then(|a| a["codec_name"].as_str())
            .unwrap_or("")
            .to_string(),
        color_space: String::new(),
        channels: audio.map(|a| num(&a["channels"]) as u32).unwrap_or(0),
        sample_rate: audio.map(|a| num(&a["sample_rate"]) as u32).unwrap_or(0),
        decoder: Vec::new(),
    };

    if let Some(v) = video {
        let codec = v["codec_name"].as_str().unwrap_or("").to_string();
        let mut w = num(&v["width"]) as u32;
        let mut h = num(&v["height"]) as u32;
        if w == 0 || h == 0 {
            if codec == "webp" {
                bail!("FFmpeg cannot read animated WebP files. Convert it to GIF with another tool first.");
            }
            bail!(unreadable);
        }
        // Non-square pixels: work at the size the picture is displayed.
        let sar = ratio(v["sample_aspect_ratio"].as_str());
        if sar > 0.0 && (sar - 1.0).abs() > 0.001 {
            w = ((w as f64 * sar).round() as u32).max(1);
        }
        let rotation = v["side_data_list"]
            .as_array()
            .and_then(|l| l.iter().find_map(|d| d["rotation"].as_i64()))
            .unwrap_or(0);
        if rotation.rem_euclid(180) == 90 {
            std::mem::swap(&mut w, &mut h);
        }
        let packets = num(&v["nb_read_packets"]) as u64;
        let still_container = format.ends_with("_pipe") || format == "image2" || format == "ico";
        let animated = packets > 1 && !(format == "ico");
        m.kind = if animated && !(still_container && packets <= 1) {
            Kind::Video
        } else {
            Kind::Image
        };
        let mut fps = ratio(v["avg_frame_rate"].as_str());
        if !(0.5..=240.0).contains(&fps) {
            fps = ratio(v["r_frame_rate"].as_str());
        }
        if !(0.5..=240.0).contains(&fps) {
            fps = 30.0;
        }
        if duration <= 0.0 && m.kind == Kind::Video {
            duration = packets as f64 / fps;
        }
        m.width = w;
        m.height = h;
        m.fps = if m.kind == Kind::Video { fps } else { 0.0 };
        m.duration = if m.kind == Kind::Video { duration } else { 0.0 };
        m.color_space = v["color_space"].as_str().unwrap_or("").to_string();

        let pix = v["pix_fmt"].as_str().unwrap_or("");
        let vp_alpha = v["tags"]["alpha_mode"].as_str() == Some("1")
            || v["tags"]["ALPHA_MODE"].as_str() == Some("1");
        m.has_alpha = vp_alpha
            || pix.starts_with("rgba")
            || pix.starts_with("bgra")
            || pix.starts_with("argb")
            || pix.starts_with("abgr")
            || pix.starts_with("yuva")
            || pix.starts_with("gbrap")
            || pix.starts_with("ya")
            || pix == "pal8";
        if vp_alpha && codec == "vp9" {
            m.decoder = vec!["-c:v".into(), "libvpx-vp9".into()];
        } else if vp_alpha && codec == "vp8" {
            m.decoder = vec!["-c:v".into(), "libvpx".into()];
        }
        m.codec = codec;
    }
    Ok(m)
}
