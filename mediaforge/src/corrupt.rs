//! Damage applied to compressed data. The results are decoded with FFmpeg's
//! error tolerance and encoded again, so the file you download is always valid.

use crate::fx::Rng;

#[derive(Debug, Clone, Copy, PartialEq)]
enum FrameType {
    Intra,
    Other,
}

struct Frame {
    data: Vec<u8>,
    kind: FrameType,
}

/// Offsets of every MPEG-4 "video object plane" start code (00 00 01 B6).
fn vop_offsets(data: &[u8]) -> Vec<usize> {
    data.windows(4)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 1, 0xB6])
        .map(|(i, _)| i)
        .collect()
}

/// Split a raw MPEG-4 Part 2 stream into its header and one chunk per frame.
fn split(data: &[u8]) -> (Vec<u8>, Vec<Frame>) {
    let at = vop_offsets(data);
    if at.is_empty() {
        return (data.to_vec(), Vec::new());
    }
    let header = data[..at[0]].to_vec();
    let frames = at
        .iter()
        .enumerate()
        .map(|(i, &start)| {
            let end = at.get(i + 1).copied().unwrap_or(data.len());
            let chunk = data[start..end].to_vec();
            // The two bits after the start code are the coding type; 0 = intra.
            let kind = match chunk.get(4) {
                Some(b) if b >> 6 == 0 => FrameType::Intra,
                _ => FrameType::Other,
            };
            Frame { data: chunk, kind }
        })
        .collect();
    (header, frames)
}

/// Remove later key frames so motion drags the old picture along, and repeat
/// some motion frames so the image "blooms". Frame count stays the same, which
/// keeps audio in sync.
fn datamosh(frames: &mut [Frame], fps: f64, amount: f32, rng: &mut Rng) {
    let n = frames.len();
    for i in 1..n {
        if frames[i].kind == FrameType::Intra {
            if let Some(j) = (i + 1..n).find(|&j| frames[j].kind == FrameType::Other) {
                frames[i] = Frame { data: frames[j].data.clone(), kind: FrameType::Other };
            } else {
                frames[i] = Frame { data: frames[i - 1].data.clone(), kind: frames[i - 1].kind };
            }
        }
    }
    let fps = fps.max(1.0) as f32;
    let gap = ((fps * (2.2 - 1.8 * amount)) as usize).max(4);
    let hold = ((fps * (0.15 + 0.85 * amount)) as usize).max(3);
    let mut i = 2 + rng.below(gap / 2 + 1);
    while i + 1 < n {
        if frames[i].kind == FrameType::Other {
            let repeat = frames[i].data.clone();
            let end = (i + 1 + hold / 2 + rng.below(hold)).min(n);
            for frame in frames.iter_mut().take(end).skip(i + 1) {
                *frame = Frame { data: repeat.clone(), kind: FrameType::Other };
            }
            i = end;
        }
        i += gap / 2 + rng.below(gap);
    }
}

/// Flip bits inside frame payloads. Start codes and frame headers are left alone.
fn flip_bits(frames: &mut [Frame], amount: f32, rng: &mut Rng) {
    for frame in frames.iter_mut().skip(1) {
        // Only the picture data: stop before any following stream header.
        let end = frame.data[4..]
            .windows(3)
            .position(|w| w == [0, 0, 1])
            .map(|p| p + 4)
            .unwrap_or(frame.data.len());
        const HEADER: usize = 10;
        if end <= HEADER + 4 || rng.unit() > 0.12 + 0.6 * amount {
            continue;
        }
        let hits = 1 + (amount * amount * 10.0) as usize + rng.below(2);
        for _ in 0..hits {
            let pos = HEADER + rng.below(end - HEADER - 2);
            let old = frame.data[pos];
            frame.data[pos] ^= 1 << rng.below(8);
            let lo = pos.saturating_sub(2);
            let hi = (pos + 3).min(frame.data.len());
            if frame.data[lo..hi].windows(3).any(|w| w == [0, 0, 1]) {
                frame.data[pos] = old;
            }
        }
    }
}

pub fn mpeg4(stream: &[u8], fps: f64, datamosh_on: bool, bitflip_on: bool, amount: f32, seed: u64) -> Vec<u8> {
    let (mut out, mut frames) = split(stream);
    let mut rng = Rng::new(seed);
    if datamosh_on {
        datamosh(&mut frames, fps, amount, &mut rng);
    }
    if bitflip_on {
        flip_bits(&mut frames, amount, &mut rng);
    }
    for f in frames {
        out.extend_from_slice(&f.data);
    }
    out
}

/// Overwrite a few bytes of JPEG scan data. Markers are never created or broken.
pub fn jpeg(data: &[u8], hits: usize, seed: u64) -> Vec<u8> {
    let mut out = data.to_vec();
    let Some(sos) = out.windows(2).position(|w| w == [0xFF, 0xDA]) else {
        return out;
    };
    let start = sos + 16;
    if out.len() < start + 64 {
        return out;
    }
    let span = out.len() - start - 2;
    let mut rng = Rng::new(seed);
    for _ in 0..hits {
        // Skip the first tenth so the damage starts partway down the picture.
        let pos = start + span / 10 + rng.below(span - span / 10);
        if out[pos] != 0xFF && out[pos - 1] != 0xFF && out[pos + 1] != 0xFF {
            out[pos] = rng.below(255) as u8;
        }
    }
    out
}

/// Stutters, reversed slices and crunchy bursts on interleaved stereo samples.
pub fn audio(samples: &mut [i16], rate: usize, amount: f32, seed: u64) {
    const CH: usize = 2;
    let total = samples.len() / CH;
    let mut rng = Rng::new(seed ^ 0xA0D1);
    let gap = (rate as f32 * (1.4 - 1.15 * amount)) as usize;
    let mut at = rng.below(gap.max(1));
    while at < total {
        let len = rate / 25 + rng.below(rate / 6 + (rate as f32 * 0.25 * amount) as usize);
        let end = (at + len).min(total);
        let region = &mut samples[at * CH..end * CH];
        match rng.below(4) {
            0 => {
                // Stutter: loop the first few milliseconds.
                let unit = (rate / 60 + rng.below(rate / 20)) * CH;
                for i in unit..region.len() {
                    region[i] = region[i % unit];
                }
            }
            1 => {
                region.reverse();
                for pair in region.chunks_exact_mut(CH) {
                    pair.swap(0, 1);
                }
            }
            2 => {
                let step = 1i16 << (6 + (amount * 5.0) as u32);
                for s in region.iter_mut() {
                    *s = (*s / step).saturating_mul(step);
                }
            }
            _ => {
                let hold = 4 + (amount * 20.0) as usize;
                for i in 0..region.len() / CH {
                    let src = i - i % hold;
                    region[i * CH] = region[src * CH];
                    region[i * CH + 1] = region[src * CH + 1];
                }
            }
        }
        at = end + gap / 2 + rng.below(gap.max(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vop(kind: u8, fill: u8) -> Vec<u8> {
        let mut v = vec![0, 0, 1, 0xB6, kind << 6];
        v.extend([fill; 40]);
        v
    }

    #[test]
    fn datamosh_keeps_frame_count_and_drops_later_keyframes() {
        let mut s = vec![0, 0, 1, 0xB0, 1];
        for i in 0..60u8 {
            s.extend(vop(if i % 10 == 0 { 0 } else { 1 }, i + 2));
        }
        let out = mpeg4(&s, 30.0, true, false, 0.5, 7);
        let (_, frames) = split(&out);
        assert_eq!(frames.len(), 60);
        assert_eq!(frames.iter().filter(|f| f.kind == FrameType::Intra).count(), 1);
    }

    #[test]
    fn same_seed_same_damage() {
        let mut s = Vec::new();
        for i in 0..30u8 {
            s.extend(vop(1, i + 2));
        }
        let a = mpeg4(&s, 30.0, false, true, 0.8, 3);
        assert_eq!(a, mpeg4(&s, 30.0, false, true, 0.8, 3));
        assert_ne!(a, s);
    }
}
