---
title: Mediaforge
sdk: docker
app_port: 7860
---

# Mediaforge

A media toolbox that opens in your browser, on your own server or your own computer. It is
written in Rust and uses FFmpeg for the codecs.

## Put it online

You get your own link, protected by a password. No terminal needed.

### Option A: Render (free, slow)

1. Unzip. On <https://github.com>, create a new repository (private is fine). Click
   **uploading an existing file**, drag in everything *inside* the `mediaforge` folder, and
   commit.
2. Sign up at <https://render.com> with your GitHub account. Choose **New > Blueprint** and
   pick the repository.
3. Type a password for `APP_PASSWORD` and deploy. The first build takes several minutes.
4. Open the `onrender.com` link. Any user name works, with your password.

The free server has a tenth of a CPU core and 512 MB of memory, so video is slow. It sleeps
after 15 idle minutes, takes about a minute to wake, and forgets uploads when it does.
Video is limited to about 720p (use Resize for bigger clips) and uploads to 200 MB.

### Option B: Hugging Face (paid PRO plan, much faster)

Creating this kind of Space needs PRO, about $9 a month, for 2 CPU cores and 16 GB.

1. Create a **New Space**, choose **Docker** then **Blank**, and make it public.
2. Under **Files**, upload everything inside the `mediaforge` folder.
3. Under **Settings > Variables and secrets**, add a *secret* named `APP_PASSWORD`.
4. Open the direct link, `https://YOURNAME-SPACENAME.hf.space`, and sign in.

A public Space shows the code to others, but not your password or files.

### Settings

Set these in the host's environment variables.

| Name | Meaning | Default online |
|---|---|---|
| `APP_PASSWORD` | Required. The server will not start without it. | none |
| `MAX_UPLOAD_MB` | Largest upload | 500 |
| `KEEP_MINUTES` | Idle time before uploads and results are deleted | 60 |
| `MAX_JOBS` | Exports running at once | 2 |
| `MAX_VIDEO_PIXELS` | Largest video frame, width times height | no limit |
| `FFMPEG_THREADS` | Threads per codec; keep low on small servers | automatic |

Everyone who has the password shares the same server.

## Run it on your own computer instead

You need **Rust** and **FFmpeg** once.

| System | Install |
|---|---|
| Windows | `winget install Rustlang.Rustup Gyan.FFmpeg` |
| macOS | `brew install rust ffmpeg` |
| Ubuntu / Debian | `sudo apt install ffmpeg`, then install Rust from <https://rustup.rs> |

Open a new terminal in this folder and run:

```
cargo run --release
```

Then open <http://localhost:8080>. The first build takes a minute or two. Press Ctrl+C to stop.

To use another port, set `PORT` (macOS/Linux: `PORT=9000 cargo run --release`,
PowerShell: `$env:PORT=9000; cargo run --release`).

## What it does

Turn on any combination of tools; one export applies them all.

| Tool | Details |
|---|---|
| Convert | Video: mp4, webm, mov, mkv, avi, m4v, wmv, flv, mpg, ts, ogv, 3gp. Picture: png, jpg, webp, avif, jxl, bmp, tiff, tga, ico, qoi, ppm. Moving picture: gif, apng, animated webp. Audio: mp3, wav, flac, ogg, opus, m4a, aac, aiff, wma, ac3. Other extensions can be typed in. |
| Between kinds | Video to audio, video to a single frame, picture to a 3 second video, audio to a waveform video or picture. |
| PNG frames | Every frame (or a chosen number per second) as a zip of PNGs. |
| Resize | Presets, width/height/percent; fit, crop, add bars or stretch. |
| Compress | Quality slider, or a target size in MB for video, audio, jpg, webp and avif. |
| Chroma key | Any colour, picked from the picture. Tolerance, soft edges, spill removal. Leave transparent or fill with a colour or picture. |
| Invert and recolour | Invert all, invert one colour, change colour A to B, swap two colours, or map shadows to one colour and highlights to another. |
| Corrupt | Datamosh (video), broken compressed data, signal glitch, pixel sort, audio stutter and crunch. Same seed, same result. |
| Trim and sound | Start and end times, frame rate, remove audio. |

Corrupted files are decoded and encoded again cleanly, so they **look broken but play normally**.

Transparency survives in png, webp, gif, apng, tiff, tga, qoi, ico, webm, mov and mkv.
Other formats get a solid fill, and the export tells you.

## Limits

- "Any format" means any format your FFmpeg can read or write. Some builds lack a few
  encoders (jxl is the usual one).
- Animated WebP can be written but not read.
- iPhone HEIC photos are not reliably supported. SVG can be read by some FFmpeg builds but
  not written.
- Effects, corruption and trimming use temporary lossless files. Long HD clips can need
  several GB of free disk space while they run.
- HDR video is not tone-mapped.
- There are no separate user accounts, just the one password. Run on your own computer,
  it only accepts requests addressed to `localhost`.

## Testing

Developed and tested on Linux with FFmpeg 6.1, which is also what the Dockerfile installs.
The container image itself has not been built yet, and nothing has been tried on Render or
Hugging Face. Windows, macOS and newer FFmpeg versions have not been tested.

```
cargo test --release
cargo build --release && python3 tests/e2e.py   # needs the Python "requests" package
python3 tests/hosted.py                         # online protections and memory use (Linux)
```

## Code map

| File | What is in it |
|---|---|
| `src/main.rs` | Web server, uploads, job queue |
| `src/hosting.rs` | Password, limits and other settings for running online |
| `src/engine.rs` | The processing pipeline |
| `src/fx.rs` | Chroma key, colour tools, signal glitch, pixel sort |
| `src/corrupt.rs` | Datamosh, data corruption, audio glitch |
| `src/formats.rs` | Encoder settings for each format |
| `static/` | The browser interface |

The bundled Archivo font is under the SIL Open Font License (`static/archivo-LICENSE.txt`).
