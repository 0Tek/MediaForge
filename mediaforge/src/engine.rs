//! The job pipeline. Up to four stages, each skipped when not needed:
//!
//! 1. stream corruption (datamosh / bit flips) -> lossless intermediate
//! 2. pixel effects in Rust (key, colour, glitch) -> lossless intermediate
//! 3. audio glitch -> WAV
//! 4. final encode to the chosen format

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;

use crate::corrupt;
use crate::ffmpeg::{self, Kind, Media};
use crate::formats::{self, Target};
use crate::fx::{Background, Pipeline, Rgb};
use crate::options::{parse_color, Options};

pub trait Reporter: Sync {
    fn progress(&self, stage: &str, fraction: f64);
    fn cancel_flag(&self) -> &AtomicBool;
}

pub struct Output {
    pub path: PathBuf,
    pub ext: String,
    pub note: Option<String>,
}

/// The picture source as it moves through the stages.
struct Video {
    path: PathBuf,
    input_args: Vec<String>,
    /// Trim and scale still waiting to be applied (by whichever stage runs first).
    pre: Vec<String>,
    filters: Vec<String>,
    /// YUV matrix of the source, used whenever frames are converted to RGB.
    matrix: &'static str,
    width: u32,
    height: u32,
    fps: f64,
    duration: f64,
    alpha: bool,
    /// True once frames have been through an RGB intermediate.
    rgb: bool,
}

struct Audio {
    path: PathBuf,
    pre: Vec<String>,
}

fn strs<const N: usize>(a: [&str; N]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn even(v: u32) -> u32 {
    (v / 2 * 2).max(2)
}

/// Returns (ffmpeg filter, output width, output height) for a resize request.
fn resize_filter(o: &Options, w: u32, h: u32) -> (Option<String>, u32, u32) {
    let Some(r) = &o.resize else { return (None, w, h) };
    let (sw, sh) = (w as f64, h as f64);
    let round = |v: f64| (v.round() as u32).clamp(1, 8192);
    if r.percent > 0.0 {
        let (nw, nh) = (round(sw * r.percent / 100.0), round(sh * r.percent / 100.0));
        return (Some(format!("scale={nw}:{nh}:flags=lanczos")), nw, nh);
    }
    let (bw, bh) = (r.width, r.height);
    if bw == 0 && bh == 0 {
        return (None, w, h);
    }
    if bw == 0 || bh == 0 {
        let k = if bw > 0 { bw as f64 / sw } else { bh as f64 / sh };
        let nw = if bw > 0 { bw } else { round(sw * k) };
        let nh = if bh > 0 { bh } else { round(sh * k) };
        return (Some(format!("scale={nw}:{nh}:flags=lanczos")), nw, nh);
    }
    match r.mode.as_str() {
        "stretch" => (Some(format!("scale={bw}:{bh}:flags=lanczos")), bw, bh),
        "crop" => {
            let k = (bw as f64 / sw).max(bh as f64 / sh);
            let (cw, ch) = (round(sw * k).max(bw), round(sh * k).max(bh));
            (Some(format!("scale={cw}:{ch}:flags=lanczos,crop={bw}:{bh}")), bw, bh)
        }
        "pad" => {
            let k = (bw as f64 / sw).min(bh as f64 / sh);
            let (cw, ch) = (round(sw * k).min(bw), round(sh * k).min(bh));
            (
                Some(format!(
                    "scale={cw}:{ch}:flags=lanczos,format=rgba,pad={bw}:{bh}:(ow-iw)/2:(oh-ih)/2:color=black@0"
                )),
                bw,
                bh,
            )
        }
        _ => {
            let k = (bw as f64 / sw).min(bh as f64 / sh);
            let (nw, nh) = (round(sw * k), round(sh * k));
            (Some(format!("scale={nw}:{nh}:flags=lanczos")), nw, nh)
        }
    }
}

/// Untagged HD video is BT.709 by convention; FFmpeg would otherwise assume 601.
fn yuv_matrix(m: &Media) -> &'static str {
    match m.color_space.as_str() {
        "bt709" => "bt709",
        "bt2020nc" | "bt2020c" => "bt2020",
        "" | "unknown" if m.kind == Kind::Video && m.height >= 720 => "bt709",
        _ => "bt601",
    }
}

fn intermediate_args() -> Vec<String> {
    strs(["-c:v", "ffv1", "-level", "3", "-pix_fmt", "bgra", "-an"])
}

fn apply_input(cmd: &mut Command, pre: &[String], args: &[String], path: &Path) {
    cmd.args(pre).args(args);
    ffmpeg::input(cmd, path);
}

fn load_background(path: &Path, w: u32, h: u32) -> Result<Vec<u8>> {
    let mut cmd = ffmpeg::command();
    ffmpeg::input(&mut cmd, path);
    cmd.arg("-vf")
        .arg(format!("scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},format=rgba"))
        .args(["-frames:v", "1", "-f", "rawvideo", "-"]);
    let out = cmd.output()?;
    if !out.status.success() || out.stdout.len() != (w * h * 4) as usize {
        bail!("The replacement background could not be read as an image.");
    }
    Ok(out.stdout)
}

/// Stream raw frames out of one ffmpeg, through Rust, into another.
fn pixel_pass(
    src: &Video,
    fx: &Pipeline,
    out: &Path,
    rep: &dyn Reporter,
) -> Result<()> {
    let (w, h) = (src.width as usize, src.height as usize);
    let frame_len = w * h * 4;
    let still = src.fps <= 0.0;

    let mut filters = src.filters.clone();
    filters.push(format!("scale=in_color_matrix={},format=rgba", src.matrix));
    let mut dec = ffmpeg::command();
    apply_input(&mut dec, &src.pre, &src.input_args, &src.path);
    dec.arg("-vf").arg(filters.join(",")).args(["-map", "0:v:0"]);
    if still {
        dec.args(["-frames:v", "1"]);
    }
    dec.args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"]);
    dec.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

    let fps = if still { 25.0 } else { src.fps };
    let mut enc = ffmpeg::command();
    enc.args(["-f", "rawvideo", "-pix_fmt", "rgba", "-s"])
        .arg(format!("{w}x{h}"))
        .arg("-framerate")
        .arg(format!("{fps}"))
        .args(["-i", "-"]);
    if still {
        enc.args(["-frames:v", "1", "-pix_fmt", "rgba", "-c:v", "png"]);
    } else {
        enc.args(intermediate_args());
    }
    ffmpeg::limit_threads(&mut enc);
    enc.arg(out);
    enc.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());

    let mut dec = ffmpeg::KillOnDrop(dec.spawn().context("Could not start ffmpeg.")?);
    let mut enc = ffmpeg::KillOnDrop(enc.spawn().context("Could not start ffmpeg.")?);
    let dec_log = ffmpeg::drain_stderr(dec.0.stderr.take().context("no stderr")?);
    let enc_log = ffmpeg::drain_stderr(enc.0.stderr.take().context("no stderr")?);
    let mut reader = dec.0.stdout.take().context("no stdout")?;
    let mut writer = enc.0.stdin.take().context("no stdin")?;

    let total = if still { 1.0 } else { (src.duration * fps).max(1.0) };
    // Process a few frames at once, bounded so large video stays within memory.
    let batch = (rayon::current_num_threads() * 2)
        .min((256 << 20) / frame_len.max(1))
        .max(1);
    let mut done: u64 = 0;
    loop {
        if rep.cancel_flag().load(Ordering::Relaxed) {
            bail!("Cancelled.");
        }
        let mut frames = Vec::with_capacity(batch);
        for _ in 0..batch {
            let mut buf = vec![0u8; frame_len];
            match reader.read_exact(&mut buf) {
                Ok(()) => frames.push(buf),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e.into()),
            }
        }
        if frames.is_empty() {
            break;
        }
        frames
            .par_iter_mut()
            .enumerate()
            .for_each(|(i, f)| fx.apply(f, w, h, done + i as u64));
        for f in &frames {
            if writer.write_all(f).is_err() {
                drop(writer);
                let _ = enc.0.wait();
                bail!("Encoding failed.\n{}", enc_log.join().unwrap_or_default());
            }
        }
        done += frames.len() as u64;
        rep.progress("Applying effects", done as f64 / total);
    }
    drop(writer);
    let enc_status = enc.0.wait()?;
    let dec_status = dec.0.wait()?;
    if !dec_status.success() || done == 0 {
        bail!("Decoding failed.\n{}", dec_log.join().unwrap_or_default());
    }
    if !enc_status.success() {
        bail!("Encoding failed.\n{}", enc_log.join().unwrap_or_default());
    }
    Ok(())
}

/// Datamosh / bit-flip: re-encode to MPEG-4, damage it in Rust, decode what survives.
fn stream_pass(src: &mut Video, o: &Options, dir: &Path, rep: &dyn Reporter) -> Result<()> {
    let c = o.corrupt.as_ref().context("no corruption settings")?;
    let raw = dir.join("stage.m4v");
    let fps = if src.fps > 0.0 { src.fps } else { 30.0 };
    let (w, h) = (even(src.width), even(src.height));

    let mut filters = src.filters.clone();
    let matrix = src.matrix;
    filters.push(format!("scale={w}:{h}:out_color_matrix={matrix},format=yuv420p"));
    filters.push(format!("fps={fps}"));
    let mut cmd = ffmpeg::command();
    apply_input(&mut cmd, &src.pre, &src.input_args, &src.path);
    cmd.arg("-vf")
        .arg(filters.join(","))
        .args(["-map", "0:v:0", "-an", "-c:v", "mpeg4", "-q:v", "3", "-bf", "0", "-g"])
        .arg(format!("{}", ((fps * 2.0) as u32).max(10)))
        .args(["-f", "m4v"]);
    ffmpeg::limit_threads(&mut cmd);
    cmd.arg(&raw);
    let dur = src.duration.max(0.1);
    ffmpeg::run(cmd, rep.cancel_flag(), |t| rep.progress("Preparing stream", t / dur))?;

    let stream = std::fs::read(&raw)?;
    let damaged = corrupt::mpeg4(&stream, fps, c.datamosh, c.bitstream, c.intensity / 100.0, c.seed);
    std::fs::write(&raw, damaged)?;

    let out = dir.join("corrupted.mkv");
    let mut cmd = ffmpeg::command();
    cmd.args(["-max_error_rate", "1", "-err_detect", "ignore_err", "-ec", "0"])
        .arg("-framerate")
        .arg(format!("{fps}"))
        .args(["-f", "m4v"]);
    ffmpeg::input(&mut cmd, &raw);
    cmd.arg("-vf")
        .arg(format!("scale={w}:{h}:in_color_matrix={matrix},format=bgra,setpts=N/({fps}*TB)"))
        .arg("-r")
        .arg(format!("{fps}"))
        .args(intermediate_args());
    ffmpeg::limit_threads(&mut cmd);
    cmd.arg(&out);
    ffmpeg::run(cmd, rep.cancel_flag(), |t| rep.progress("Corrupting", t / dur))?;

    *src = Video {
        path: out,
        input_args: vec![],
        pre: vec![],
        filters: vec![],
        matrix,
        width: w,
        height: h,
        fps,
        duration: src.duration,
        alpha: false,
        rgb: true,
    };
    Ok(())
}

/// Damage the scan data of a JPEG copy of a still picture.
fn jpeg_pass(src: &mut Video, o: &Options, flatten: Rgb, dir: &Path, rep: &dyn Reporter) -> Result<()> {
    let c = o.corrupt.as_ref().context("no corruption settings")?;
    // JPEG has no transparency, so flatten first.
    let flat = dir.join("flat.png");
    let solid = Pipeline::from_options(&Options::default()).map(|mut p| {
        p.flatten = Some(flatten);
        p
    })?;
    pixel_pass(src, &solid, &flat, rep)?;

    let jpg = dir.join("stage.jpg");
    let mut cmd = ffmpeg::command();
    ffmpeg::input(&mut cmd, &flat);
    cmd.args(["-frames:v", "1", "-c:v", "mjpeg", "-pix_fmt", "yuvj420p", "-q:v", "3"])
        .arg(&jpg);
    ffmpeg::run(cmd, rep.cancel_flag(), |_| {})?;

    let clean = std::fs::read(&jpg)?;
    let out = dir.join("corrupted.png");
    let mut hits = 1 + (c.intensity / 100.0 * 24.0) as usize;
    loop {
        std::fs::write(&jpg, corrupt::jpeg(&clean, hits, c.seed))?;
        let mut cmd = ffmpeg::command();
        cmd.args(["-max_error_rate", "1", "-err_detect", "ignore_err"]);
        ffmpeg::input(&mut cmd, &jpg);
        cmd.args(["-frames:v", "1", "-pix_fmt", "rgba"]).arg(&out);
        let ok = ffmpeg::run(cmd, rep.cancel_flag(), |_| {}).is_ok()
            && std::fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false);
        if ok {
            break;
        }
        if hits == 0 {
            bail!("The picture could not be corrupted and stay readable.");
        }
        hits /= 2;
    }
    *src = Video {
        path: out,
        input_args: vec![],
        pre: vec![],
        filters: vec![],
        matrix: src.matrix,
        alpha: false,
        rgb: true,
        width: src.width,
        height: src.height,
        fps: 0.0,
        duration: 0.0,
    };
    Ok(())
}

fn audio_pass(a: &mut Audio, o: &Options, rate: u32, dur: f64, dir: &Path, rep: &dyn Reporter) -> Result<()> {
    let c = o.corrupt.as_ref().context("no corruption settings")?;
    let rate = if rate == 0 { 48_000 } else { rate.clamp(8_000, 192_000) } as usize;
    let raw = dir.join("audio.raw");
    let mut cmd = ffmpeg::command();
    apply_input(&mut cmd, &a.pre, &[], &a.path);
    cmd.args(["-map", "0:a:0", "-vn", "-ac", "2", "-ar"])
        .arg(rate.to_string())
        .args(["-f", "s16le"])
        .arg(&raw);
    let dur = dur.max(0.1);
    ffmpeg::run(cmd, rep.cancel_flag(), |t| rep.progress("Reading audio", t / dur))?;

    let bytes = std::fs::read(&raw)?;
    let mut samples: Vec<i16> = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    drop(bytes);
    corrupt::audio(&mut samples, rate, c.intensity / 100.0, c.seed);
    let mut w = BufWriter::new(File::create(&raw)?);
    for s in &samples {
        w.write_all(&s.to_le_bytes())?;
    }
    w.flush()?;

    let wav = dir.join("audio.wav");
    let mut cmd = ffmpeg::command();
    cmd.args(["-f", "s16le", "-ac", "2", "-ar"]).arg(rate.to_string());
    ffmpeg::input(&mut cmd, &raw);
    cmd.arg(&wav);
    ffmpeg::run(cmd, rep.cancel_flag(), |_| {})?;
    *a = Audio { path: wav, pre: vec![] };
    Ok(())
}

pub fn run(
    source: &Media,
    opts: &Options,
    background: Option<&Path>,
    dir: &Path,
    rep: &dyn Reporter,
) -> Result<Output> {
    let ext = match opts.output.as_str() {
        "same" => formats::canonical(&source.ext),
        other => formats::canonical(other),
    };
    let target = formats::target(&ext, source);
    let corrupt = opts.corrupt.clone().unwrap_or_default();

    if source.kind == Kind::Audio && matches!(target, Target::Animation | Target::Frames) {
        bail!("An audio file can become audio, a waveform video or a waveform picture. Pick one of those formats.");
    }
    if target == Target::Audio && !source.has_audio {
        bail!("This file has no audio track, so there is nothing to save as {ext}.");
    }

    // Trim.
    let mut pre = Vec::new();
    let mut duration = source.duration;
    if let Some(t) = &opts.trim {
        if source.kind != Kind::Image {
            if t.start > 0.0 {
                if duration > 0.0 && t.start >= duration {
                    bail!("Trim start is past the end of the file.");
                }
                pre.extend(["-ss".to_string(), format!("{}", t.start)]);
                duration -= t.start;
            }
            if t.end > t.start {
                pre.extend(["-t".to_string(), format!("{}", t.end - t.start)]);
                duration = duration.min(t.end - t.start);
            }
        }
    }
    let duration = duration.max(0.0);

    let mut audio = (source.has_audio && !opts.mute).then(|| Audio { path: source.path.clone(), pre: pre.clone() });
    if target == Target::Audio && opts.mute {
        bail!("Turn off \"Remove audio\" to export an audio file.");
    }
    if corrupt.audio && matches!(target, Target::Audio | Target::Video) {
        if let Some(a) = audio.as_mut() {
            audio_pass(a, opts, source.sample_rate, duration, dir, rep)?;
        } else if target == Target::Audio {
            bail!("This file has no audio to glitch.");
        }
    }

    if target == Target::Audio {
        let out = dir.join(format!("out.{ext}"));
        encode_audio(audio.as_ref().context("no audio")?, &ext, opts, duration, source.channels, &out, rep)?;
        return Ok(Output { path: out, ext, note: None });
    }

    // Audio input shown as a picture.
    if source.kind == Kind::Audio {
        let out = dir.join(format!("out.{ext}"));
        let a = audio.context("no audio")?;
        let mut cmd = ffmpeg::command();
        apply_input(&mut cmd, &a.pre, &[], &a.path);
        if target == Target::Still {
            cmd.args(["-filter_complex", "[0:a]showwavespic=s=1600x500:colors=white[v]", "-map", "[v]", "-frames:v", "1"]);
        } else {
            cmd.args(["-filter_complex", "[0:a]showwaves=s=1280x720:mode=cline:rate=30:colors=white,format=yuv420p[v]"])
                .args(["-map", "[v]", "-map", "0:a:0"])
                .args(formats::video_args(&ext, 80, None, false))
                .args(formats::audio_args(&ext, 192, source.channels));
        }
        cmd.arg(&out);
        let d = duration.max(0.1);
        ffmpeg::run(cmd, rep.cancel_flag(), |t| rep.progress("Drawing waveform", t / d))?;
        return Ok(Output { path: out, ext, note: None });
    }

    // Picture source.
    let (scale, width, height) = resize_filter(opts, source.width, source.height);
    if let Some(limit) = std::env::var("MAX_VIDEO_PIXELS").ok().and_then(|v| v.parse::<u64>().ok()) {
        let pixels = width as u64 * height as u64;
        // Single pictures need far less memory than moving ones.
        let moving = source.kind == Kind::Video && target != Target::Still;
        let allowed = if moving { limit } else { limit.saturating_mul(16) };
        if limit > 0 && pixels > allowed {
            bail!(
                "{width}×{height} is too large for this server. Turn on Resize and choose {}.",
                if moving { "1280 × 720 or smaller" } else { "a smaller size" }
            );
        }
    }
    let mut filters: Vec<String> = Vec::new();
    // Normalise sample aspect so later stages see square pixels.
    if scale.is_none() {
        filters.push(format!("scale={}:{}", source.width, source.height));
    } else if let Some(s) = scale {
        filters.push(s);
    }
    filters.push("setsar=1".into());

    let is_still_source = source.kind == Kind::Image;
    let still_out = target == Target::Still;
    let mut fps = if is_still_source { 0.0 } else { opts.fps.unwrap_or(source.fps) };
    if target == Target::Animation && opts.fps.is_none() && fps > 25.0 {
        fps = 25.0;
    }
    if fps > 0.0 && !still_out {
        filters.push(format!("fps={fps}"));
    }

    let mut video = Video {
        path: source.path.clone(),
        input_args: source.decoder.clone(),
        pre,
        filters,
        matrix: yuv_matrix(source),
        width,
        height,
        fps: if still_out { 0.0 } else { fps },
        duration: if still_out { 0.0 } else { duration },
        alpha: source.has_alpha || opts.resize.as_ref().is_some_and(|r| r.mode == "pad"),
        rgb: false,
    };
    // A single image out of a video: seek to the chosen moment.
    if still_out && !is_still_source {
        let at = opts.time.min((source.duration - 1.0 / source.fps.max(1.0)).max(0.0));
        video.pre = vec!["-ss".into(), format!("{at}")];
    }

    let mut fx = Pipeline::from_options(opts)?;
    let flatten_color: Rgb = match &opts.chroma {
        Some(c) if c.background == "color" => parse_color(&c.bg_color)?,
        _ if is_still_source => [255, 255, 255],
        _ => [0, 0, 0],
    };

    if (corrupt.datamosh || corrupt.bitstream) && !is_still_source && !still_out {
        stream_pass(&mut video, opts, dir, rep)?;
    }
    if corrupt.bitstream && (is_still_source || still_out) {
        jpeg_pass(&mut video, opts, flatten_color, dir, rep)?;
    }

    // Replacement background.
    let wants_image = opts.chroma.as_ref().is_some_and(|c| c.background == "image");
    if wants_image {
        let path = background.context("Choose a background image for the chroma key first.")?;
        fx.background = Background::Image(Arc::new(load_background(path, video.width, video.height)?));
    }

    let keyed = opts.chroma.is_some() && matches!(fx.background, Background::Transparent);
    video.alpha = video.alpha || keyed;
    if matches!(fx.background, Background::Color(_) | Background::Image(_)) {
        video.alpha = false;
    }
    let keeps_alpha = formats::supports_alpha(&ext);
    let mut note = None;
    if video.alpha && !keeps_alpha {
        fx.flatten = Some(flatten_color);
        if keyed {
            note = Some(format!(
                ".{ext} cannot store transparency, so keyed areas were filled with a solid colour. Use PNG, WebP, GIF, WebM or MOV to keep it."
            ));
        }
        video.alpha = false;
    }

    // A still used as a clip is rendered to PNG first, which FFmpeg can loop.
    if !fx.is_noop() || (is_still_source && target == Target::Video) {
        let out = dir.join(if video.fps <= 0.0 { "fx.png" } else { "fx.mkv" });
        pixel_pass(&video, &fx, &out, rep)?;
        video = Video {
            path: out,
            input_args: vec![],
            pre: vec![],
            filters: vec![],
            rgb: true,
            ..video
        };
    }

    let (path, ext, extra) = encode_picture(&video, audio.as_ref(), &ext, target, opts, source, dir, rep)?;
    Ok(Output { path, ext, note: extra.or(note) })
}

fn encode_audio(
    a: &Audio,
    ext: &str,
    opts: &Options,
    duration: f64,
    channels: u32,
    out: &Path,
    rep: &dyn Reporter,
) -> Result<()> {
    let c = opts.compress.clone();
    let mut kbps = c.as_ref().map(|c| formats::audio_bitrate(c.quality)).unwrap_or(192);
    if let Some(mb) = c.as_ref().map(|c| c.target_mb).filter(|m| *m > 0.0) {
        if duration <= 0.0 {
            bail!("The length of this file is unknown, so a target size cannot be worked out.");
        }
        kbps = ((mb * 8000.0 / duration * 0.96) as u32).min(320);
        if kbps < 8 {
            bail!("That target size is too small for audio this long.");
        }
    }
    let mut cmd = ffmpeg::command();
    apply_input(&mut cmd, &a.pre, &[], &a.path);
    cmd.args(["-map", "0:a:0", "-vn"]).args(formats::audio_args(ext, kbps, channels)).arg(out);
    let d = duration.max(0.1);
    ffmpeg::run(cmd, rep.cancel_flag(), |t| rep.progress("Encoding", t / d))
}

#[allow(clippy::too_many_arguments)]
fn encode_picture(
    v: &Video,
    audio: Option<&Audio>,
    ext: &str,
    target: Target,
    opts: &Options,
    source: &Media,
    dir: &Path,
    rep: &dyn Reporter,
) -> Result<(PathBuf, String, Option<String>)> {
    let compress = opts.compress.clone();
    let target_mb = compress.as_ref().map(|c| c.target_mb).unwrap_or(0.0);
    let dur = if v.duration > 0.0 { v.duration } else { 3.0 };
    let progress = |t: f64| rep.progress("Encoding", t / dur);

    // Arguments that open the picture input.
    let open = |cmd: &mut Command| {
        // A still image turned into motion is held for three seconds.
        if v.fps <= 0.0 && target == Target::Video {
            cmd.args(["-loop", "1", "-framerate", "30", "-t", "3"]);
        }
        apply_input(cmd, &v.pre, &v.input_args, &v.path);
    };

    if target == Target::Frames {
        let frames = dir.join("frames");
        std::fs::create_dir_all(&frames)?;
        let mut cmd = ffmpeg::command();
        open(&mut cmd);
        let mut chain = v.filters.clone();
        chain.push("format=rgba".into());
        let q = compress.as_ref().map(|c| c.quality).unwrap_or(100);
        if q < 90 {
            let colors = (16 + q * 239 / 90).min(256);
            cmd.arg("-filter_complex").arg(format!(
                "[0:v]{},split[a][b];[a]palettegen=max_colors={colors}:stats_mode=single[p];[b][p]paletteuse=new=1:alpha_threshold=128",
                chain.join(",")
            ));
        } else {
            cmd.arg("-vf").arg(chain.join(",")).args(["-pix_fmt", if v.alpha { "rgba" } else { "rgb24" }]);
        }
        if v.fps <= 0.0 {
            cmd.args(["-frames:v", "1"]);
        }
        cmd.arg(frames.join("frame_%06d.png"));
        ffmpeg::run(cmd, rep.cancel_flag(), progress)?;

        let out = dir.join("frames.zip");
        let mut names: Vec<_> = std::fs::read_dir(&frames)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        names.sort();
        let mut zip = zip::ZipWriter::new(BufWriter::new(File::create(&out)?));
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .large_file(true);
        for (i, p) in names.iter().enumerate() {
            if rep.cancel_flag().load(Ordering::Relaxed) {
                bail!("Cancelled.");
            }
            zip.start_file(p.file_name().context("name")?.to_string_lossy(), stored)?;
            std::io::copy(&mut File::open(p)?, &mut zip)?;
            std::fs::remove_file(p)?;
            rep.progress("Zipping", (i + 1) as f64 / names.len() as f64);
        }
        zip.finish()?.flush()?;
        let note = format!("{} PNG frame{}.", names.len(), if names.len() == 1 { "" } else { "s" });
        return Ok((out, "zip".into(), Some(note)));
    }

    let out = dir.join(format!("out.{ext}"));
    let quality = compress.as_ref().map(|c| c.quality);

    if target == Target::Still {
        let encode = |q: u32, scale: f64| -> Result<()> {
            let mut cmd = ffmpeg::command();
            open(&mut cmd);
            let mut chain = v.filters.clone();
            if ext == "ico" {
                chain.push("scale='min(256,iw)':'min(256,ih)':force_original_aspect_ratio=decrease".into());
            }
            if ext == "avif" {
                chain.push("scale='max(2,trunc(iw/2)*2)':'max(2,trunc(ih/2)*2)'".into());
            }
            if scale < 1.0 {
                chain.push(format!("scale='max(1,iw*{scale})':-1"));
            }
            if ext == "png" && q < 90 {
                let colors = (16 + q * 239 / 90).min(256);
                chain.push("format=rgba".into());
                cmd.arg("-filter_complex").arg(format!(
                    "[0:v]{},split[a][b];[a]palettegen=max_colors={colors}[p];[b][p]paletteuse=alpha_threshold=128",
                    chain.join(",")
                ));
            } else {
                if !chain.is_empty() {
                    cmd.arg("-vf").arg(chain.join(","));
                }
                cmd.args(formats::image_args(ext, q));
            }
            cmd.args(["-frames:v", "1"]);
            if matches!(ext, "png" | "jpg" | "bmp" | "tiff" | "tga" | "qoi" | "ppm" | "jxl") {
                cmd.args(["-update", "1"]);
            }
            ffmpeg::limit_threads(&mut cmd);
            cmd.arg(&out);
            ffmpeg::run(cmd, rep.cancel_flag(), |_| {})
        };

        if target_mb > 0.0 {
            if !matches!(ext, "jpg" | "webp" | "avif") {
                bail!("A target size for pictures works with JPG, WebP or AVIF. Choose one of those formats.");
            }
            let limit = (target_mb * 1e6) as u64;
            // Highest quality that fits; shrink the picture if even the lowest does not.
            for scale in [1.0, 0.7, 0.5, 0.35, 0.25] {
                let (mut lo, mut hi, mut best) = (1u32, 100u32, 0u32);
                while lo <= hi {
                    let mid = (lo + hi) / 2;
                    rep.progress("Fitting target size", 1.0 - (hi - lo) as f64 / 100.0);
                    encode(mid, scale)?;
                    if std::fs::metadata(&out)?.len() <= limit {
                        best = mid;
                        lo = mid + 1;
                    } else if mid == 1 {
                        break;
                    } else {
                        hi = mid - 1;
                    }
                }
                if best > 0 {
                    encode(best, scale)?;
                    let note = (scale < 1.0).then(|| format!("Scaled to {:.0}% to fit the target size.", scale * 100.0));
                    return Ok((out, ext.into(), note));
                }
            }
            bail!("The picture cannot be made that small. Try a larger target or resize it first.");
        }
        encode(quality.unwrap_or(90), 1.0)?;
        return Ok((out, ext.into(), None));
    }

    let quality = quality.unwrap_or(80);
    let known_video = formats::VIDEO.contains(&ext);

    if target == Target::Animation {
        if target_mb > 0.0 {
            bail!("A target size is not available for animated pictures. Lower the quality, size or frame rate instead.");
        }
        let mut cmd = ffmpeg::command();
        open(&mut cmd);
        let mut chain = v.filters.clone();
        match ext {
            "gif" => {
                let colors = (16 + quality * 239 / 90).min(256);
                chain.push("format=rgba".into());
                let palette = dir.join("palette.png");
                let mut first = ffmpeg::command();
                open(&mut first);
                first
                    .arg("-vf")
                    .arg(format!(
                        "{},palettegen=max_colors={colors}:reserve_transparent=1",
                        chain.join(",")
                    ))
                    .args(["-frames:v", "1", "-update", "1"]);
                ffmpeg::limit_threads(&mut first);
                first.arg(&palette);
                ffmpeg::run(first, rep.cancel_flag(), |t| rep.progress("Choosing colours", t / dur))?;
                ffmpeg::input(&mut cmd, &palette);
                cmd.arg("-filter_complex").arg(format!(
                    "[0:v]{}[v];[v][1:v]paletteuse=alpha_threshold=128:dither=sierra2_4a",
                    chain.join(",")
                ));
                cmd.args(["-loop", "0"]);
            }
            "webp" => {
                if !chain.is_empty() {
                    cmd.arg("-vf").arg(chain.join(","));
                }
                cmd.args(["-c:v", "libwebp_anim", "-loop", "0", "-quality"]).arg(quality.to_string());
            }
            _ => {
                if !chain.is_empty() {
                    cmd.arg("-vf").arg(chain.join(","));
                }
                cmd.args(["-c:v", "apng", "-plays", "0", "-f", "apng"]);
            }
        }
        ffmpeg::limit_threads(&mut cmd);
        cmd.arg("-an").arg(&out);
        ffmpeg::run(cmd, rep.cancel_flag(), progress)?;
        return Ok((out, ext.into(), None));
    }

    // Video.
    let alpha = v.alpha && matches!(ext, "webm" | "mov" | "mkv");
    let mut chain = v.filters.clone();
    if known_video {
        let mut scale = String::from("scale='max(2,trunc(iw/2)*2)':'max(2,trunc(ih/2)*2)'");
        if v.rgb || v.alpha || matches!(source.kind, Kind::Image) || source.codec == "gif" {
            scale.push_str(":out_color_matrix=bt709:out_range=tv");
        }
        chain.push(scale);
    }
    let mut tags: Vec<String> = Vec::new();
    if known_video && (v.rgb || matches!(source.kind, Kind::Image) || source.codec == "gif") {
        tags = strs(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"]);
    }
    // MPEG-1/2 only allow a fixed set of frame rates.
    if ext == "mpg" {
        let rate = if v.fps > 0.0 { v.fps } else { 30.0 };
        let near = [23.976, 24.0, 25.0, 29.97, 30.0, 50.0, 59.94, 60.0]
            .into_iter()
            .min_by(|a: &f64, b: &f64| (a - rate).abs().total_cmp(&(b - rate).abs()))
            .unwrap_or(30.0);
        tags.extend(["-r".to_string(), format!("{near}")]);
    }

    let mut audio_kbps = formats::audio_bitrate(quality).min(192);
    let mut video_kbps = None;
    if target_mb > 0.0 {
        let total = target_mb * 8000.0 / dur * 0.95;
        if audio.is_some() {
            audio_kbps = ((total * 0.12) as u32).clamp(32, 128);
        }
        let left = total - if audio.is_some() { audio_kbps as f64 } else { 0.0 };
        if left < 24.0 {
            bail!("That target size is too small for {dur:.0} seconds of video. Try a bigger target or trim the clip.");
        }
        video_kbps = Some(left as u32);
    }

    let build = |pass: Option<u8>, video_kbps: Option<u32>| -> Command {
        let mut cmd = ffmpeg::command();
        open(&mut cmd);
        let with_audio = audio.filter(|_| pass != Some(1));
        if let Some(a) = with_audio {
            apply_input(&mut cmd, &a.pre, &[], &a.path);
        }
        cmd.args(["-map", "0:v:0"]);
        if with_audio.is_some() {
            cmd.args(["-map", "1:a:0"]).args(formats::audio_args(ext, audio_kbps, source.channels));
        } else {
            cmd.arg("-an");
        }
        if !chain.is_empty() {
            cmd.arg("-vf").arg(chain.join(","));
        }
        cmd.args(formats::video_args(ext, quality, video_kbps, alpha)).args(&tags);
        ffmpeg::limit_threads(&mut cmd);
        if let Some(p) = pass {
            cmd.args(["-pass", &p.to_string(), "-passlogfile"]).arg(dir.join("passlog"));
        }
        match pass {
            Some(1) => {
                cmd.args(["-f", "null", "-"]);
            }
            _ => {
                cmd.arg(&out);
            }
        }
        cmd
    };

    let two_pass = video_kbps.is_some() && matches!(ext, "mp4" | "m4v" | "mov" | "mkv" | "webm" | "avi" | "ts");
    let mut kbps = video_kbps;
    let limit = (target_mb * 1e6) as u64;
    let mut note = None;
    for attempt in 1..=3 {
        if two_pass {
            ffmpeg::run(build(Some(1), kbps), rep.cancel_flag(), |t| rep.progress("Encoding, pass 1 of 2", t / dur))?;
            ffmpeg::run(build(Some(2), kbps), rep.cancel_flag(), |t| rep.progress("Encoding, pass 2 of 2", t / dur))?;
        } else {
            ffmpeg::run(build(None, kbps), rep.cancel_flag(), progress)?;
        }
        let Some(k) = kbps else { break };
        // Encoders can overshoot, especially on short clips.
        let size = std::fs::metadata(&out)?.len();
        if size <= limit {
            break;
        }
        if attempt == 3 {
            note = Some(format!(
                "Could not get under {target_mb} MB at this picture size. Resize or trim it and try again."
            ));
        } else {
            kbps = Some(((k as f64 * limit as f64 / size as f64 * 0.92) as u32).max(8));
        }
    }
    Ok((out, ext.into(), note))
}

/// One processed frame as PNG, for the live preview.
pub fn preview(
    source: &Media,
    opts: &Options,
    background: Option<&Path>,
    time: f64,
    dir: &Path,
    rep: &dyn Reporter,
) -> Result<PathBuf> {
    if source.kind == Kind::Audio {
        bail!("There is no picture to preview in an audio file.");
    }
    let mut o = opts.clone();
    o.output = "png".into();
    o.compress = None;
    o.time = time;
    // Video bitstream damage cannot be shown on one frame; showing the still-image
    // version instead would mislead.
    if source.kind == Kind::Video {
        if let Some(c) = &mut o.corrupt {
            c.bitstream = false;
        }
    }
    // Keep previews fast: shrink after the requested resize.
    let (_, w, h) = resize_filter(&o, source.width, source.height);
    let longest = w.max(h);
    if longest > 1100 {
        let k = 1100.0 / longest as f64;
        let mut r = o.resize.clone().unwrap_or_default();
        if r.percent > 0.0 || (r.width == 0 && r.height == 0) {
            r.percent = if r.percent > 0.0 { r.percent * k } else { 100.0 * k };
        } else {
            r.width = (r.width as f64 * k).round() as u32;
            r.height = (r.height as f64 * k).round() as u32;
        }
        o.resize = Some(r);
    }
    Ok(run(source, &o, background, dir, rep)?.path)
}
