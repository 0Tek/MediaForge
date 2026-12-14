//! What each output extension is, and how to ask FFmpeg for it.

use crate::ffmpeg::{Kind, Media};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Still,
    /// Formats that hold motion and no sound (gif, apng).
    Animation,
    Video,
    Audio,
    /// Every frame as a PNG, zipped.
    Frames,
}

pub const VIDEO: &[&str] = &[
    "mp4", "webm", "mov", "mkv", "avi", "m4v", "wmv", "flv", "mpg", "ts", "ogv", "3gp",
];
pub const ANIMATION: &[&str] = &["gif", "apng"];
pub const IMAGE: &[&str] = &["png", "jpg", "webp", "avif", "jxl", "bmp", "tiff", "tga", "ico", "qoi", "ppm"];
pub const AUDIO: &[&str] = &["mp3", "wav", "flac", "ogg", "opus", "m4a", "aac", "aiff", "wma", "ac3"];

pub fn canonical(ext: &str) -> String {
    match ext {
        "jpeg" | "jfif" => "jpg",
        "tif" => "tiff",
        "mpeg" => "mpg",
        "aif" => "aiff",
        other => other,
    }
    .to_string()
}

pub fn target(ext: &str, source: &Media) -> Target {
    if ext == "frames" {
        Target::Frames
    } else if AUDIO.contains(&ext) {
        Target::Audio
    } else if ANIMATION.contains(&ext) {
        Target::Animation
    } else if ext == "webp" && source.kind == Kind::Video {
        Target::Animation
    } else if IMAGE.contains(&ext) {
        Target::Still
    } else if VIDEO.contains(&ext) {
        Target::Video
    } else {
        // Unknown extension: let FFmpeg choose, based on what we were given.
        match source.kind {
            Kind::Image => Target::Still,
            Kind::Video => Target::Video,
            Kind::Audio => Target::Audio,
        }
    }
}

pub fn supports_alpha(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "webp" | "tiff" | "tga" | "ico" | "qoi" | "gif" | "apng" | "webm" | "mov" | "mkv" | "frames"
    )
}

pub fn audio_bitrate(quality: u32) -> u32 {
    ((quality as f64 * 2.4) as u32).clamp(32, 320)
}

pub fn audio_args(ext: &str, kbps: u32, channels: u32) -> Vec<String> {
    let br = format!("{kbps}k");
    let mut a: Vec<&str> = match ext {
        "mp3" | "avi" => vec!["-c:a", "libmp3lame", "-b:a", &br],
        "wav" => vec!["-c:a", "pcm_s16le"],
        "aiff" => vec!["-c:a", "pcm_s16be"],
        "flac" => vec!["-c:a", "flac"],
        "ogg" | "ogv" => vec!["-c:a", "libvorbis", "-b:a", &br],
        "opus" | "webm" => vec!["-c:a", "libopus", "-b:a", &br],
        "m4a" | "aac" | "mp4" | "mov" | "m4v" | "mkv" | "ts" | "3gp" => vec!["-c:a", "aac", "-b:a", &br],
        "flv" => vec!["-c:a", "aac", "-b:a", &br, "-ar", "44100"],
        "wma" | "wmv" => vec!["-c:a", "wmav2", "-b:a", &br],
        "ac3" => vec!["-c:a", "ac3", "-b:a", &br],
        "mpg" => vec!["-c:a", "mp2", "-b:a", &br],
        _ => vec![],
    };
    // Most lossy encoders here reject surround layouts.
    if channels > 2 && !matches!(ext, "wav" | "flac" | "aiff" | "ac3" | "mkv") {
        a.extend(["-ac", "2"]);
    }
    a.into_iter().map(String::from).collect()
}

/// Video codec settings. `bitrate` (kbit/s) replaces the quality setting.
pub fn video_args(ext: &str, quality: u32, bitrate: Option<u32>, alpha: bool) -> Vec<String> {
    let q = quality as f64;
    let qscale = (2.0 + (100.0 - q) * 0.22).round().to_string();
    let rate = |crf: f64| match bitrate {
        Some(k) => vec!["-b:v".to_string(), format!("{k}k")],
        None => vec!["-crf".to_string(), format!("{}", crf.round())],
    };
    let scaled = || match bitrate {
        Some(k) => vec!["-b:v".to_string(), format!("{k}k")],
        None => vec!["-q:v".to_string(), qscale.clone()],
    };
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let h264 = || {
        let mut a = s(&["-c:v", "libx264", "-preset", "medium", "-pix_fmt", "yuv420p"]);
        a.extend(rate(51.0 - q * 0.36));
        a
    };
    match ext {
        "mp4" | "m4v" => {
            let mut a = h264();
            // Without -f, FFmpeg treats ".m4v" as a bare MPEG-4 stream.
            a.extend(s(&["-movflags", "+faststart", "-f", "mp4"]));
            a
        }
        "mov" if alpha => s(&["-c:v", "prores_ks", "-profile:v", "4444", "-pix_fmt", "yuva444p10le"]),
        "mov" | "mkv" if !alpha => h264(),
        "ts" | "flv" => h264(),
        "3gp" => {
            let mut a = h264();
            a.extend(s(&["-profile:v", "baseline"]));
            a
        }
        "webm" | "mkv" => {
            let mut a = s(&["-c:v", "libvpx-vp9", "-deadline", "good", "-cpu-used", "4", "-row-mt", "1"]);
            a.extend(s(&["-pix_fmt", if alpha { "yuva420p" } else { "yuv420p" }]));
            if alpha {
                a.extend(s(&["-auto-alt-ref", "0"]));
            }
            a.extend(rate(63.0 - q * 0.5));
            if bitrate.is_none() {
                a.extend(s(&["-b:v", "0"]));
            }
            a
        }
        "avi" => {
            let mut a = s(&["-c:v", "mpeg4", "-vtag", "xvid", "-pix_fmt", "yuv420p"]);
            a.extend(scaled());
            a
        }
        "wmv" => {
            let mut a = s(&["-c:v", "wmv2", "-pix_fmt", "yuv420p"]);
            a.extend(scaled());
            a
        }
        "mpg" => {
            let mut a = s(&["-c:v", "mpeg2video", "-pix_fmt", "yuv420p"]);
            a.extend(scaled());
            a
        }
        "ogv" => {
            let mut a = s(&["-c:v", "libtheora", "-pix_fmt", "yuv420p"]);
            match bitrate {
                Some(k) => a.extend(["-b:v".to_string(), format!("{k}k")]),
                None => a.extend(["-q:v".to_string(), format!("{}", (q / 10.0).round())]),
            }
            a
        }
        _ => vec![],
    }
}

pub fn image_args(ext: &str, quality: u32) -> Vec<String> {
    let q = quality as f64;
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    match ext {
        "jpg" => {
            let mut a = s(&["-c:v", "mjpeg", "-pix_fmt", "yuvj420p", "-q:v"]);
            a.push(format!("{}", (2.0 + (100.0 - q) * 0.29).round()));
            a
        }
        "webp" => {
            let mut a = s(&["-c:v", "libwebp", "-quality"]);
            a.push(quality.to_string());
            a
        }
        "avif" => {
            let mut a = s(&["-c:v", "libaom-av1", "-still-picture", "1", "-cpu-used", "6", "-b:v", "0", "-crf"]);
            a.push(format!("{}", (63.0 - q * 0.55).round()));
            a.extend(s(&["-pix_fmt", "yuv420p"]));
            a
        }
        "jxl" => {
            let mut a = s(&["-c:v", "libjxl", "-distance"]);
            a.push(format!("{:.2}", ((100.0 - q) * 0.15).max(0.0)));
            a
        }
        "png" => s(&["-c:v", "png", "-compression_level", "9"]),
        "tiff" => s(&["-c:v", "tiff", "-compression_algo", "deflate"]),
        _ => vec![],
    }
}
