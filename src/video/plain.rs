//! The frames of a plain (unfragmented) MP4, from its sample tables: Spotify's Canvas
//! clips come so, not in fragments like YouTube's and Apple's.

use super::{Sample, Track, be32, be64, find};

/// A canvas is a few seconds long; anything past this isn't one.
const MAX_SAMPLES: usize = 10_000;

/// The values of a `(count, value)` run table (`stts`, `ctts`), one per sample.
fn runs(table: &[u8]) -> impl Iterator<Item = u32> + '_ {
    let n = be32(table, 4).unwrap_or(0) as usize;
    (0..n).map_while(|i| Some((be32(table, 8 + i * 8)?, be32(table, 12 + i * 8)?))).flat_map(|(count, value)| std::iter::repeat_n(value, count as usize))
}

/// The samples of the first track, in decode order; none if `file` isn't a whole plain MP4.
pub(super) fn samples(file: &[u8], track: &Track) -> Vec<Sample> {
    parse(file, track).unwrap_or_default()
}

fn parse(file: &[u8], track: &Track) -> Option<Vec<Sample>> {
    // shortcut: the first track, as `parse_track` takes it; canvases have no sound track.
    let stbl = find(file, &["moov", "trak", "mdia", "minf", "stbl"])?;
    let stsz = find(stbl, &["stsz"])?;
    let (fixed, count) = (be32(stsz, 4)?, be32(stsz, 8)? as usize);
    let count = count.min(MAX_SAMPLES);
    let chunks: Vec<u64> = match find(stbl, &["stco"]) {
        Some(t) => (0..be32(t, 4)? as usize).map_while(|i| be32(t, 8 + i * 4).map(u64::from)).collect(),
        None => {
            let t = find(stbl, &["co64"])?;
            (0..be32(t, 4)? as usize).map_while(|i| be64(t, 8 + i * 8)).collect()
        }
    };
    // (first chunk, counted from 1; samples in each from there)
    let stsc = find(stbl, &["stsc"])?;
    let per_chunk: Vec<(u32, u32)> = (0..be32(stsc, 4)? as usize).map_while(|i| Some((be32(stsc, 8 + i * 12)?, be32(stsc, 12 + i * 12)?))).collect();
    let mut durations = runs(find(stbl, &["stts"])?);
    let mut shifts = find(stbl, &["ctts"]).map(runs).into_iter().flatten();
    let scale = track.timescale.max(1) as f64;
    let mut out = Vec::new();
    let mut time = 0i64;
    for (i, &chunk) in chunks.iter().enumerate() {
        let per = per_chunk.iter().rev().find(|(first, _)| *first as usize <= i + 1)?.1;
        let mut at = usize::try_from(chunk).ok()?;
        for _ in 0..per {
            if out.len() >= count {
                return Some(out);
            }
            let size = if fixed != 0 { fixed } else { be32(stsz, 12 + out.len() * 4)? } as usize;
            if size == 0 || at.checked_add(size)? > file.len() {
                return None;
            }
            let shift = shifts.next().unwrap_or(0) as i32 as i64;
            out.push(Sample { at, size, pts: (time + shift - track.start) as f64 / scale });
            at += size;
            time += i64::from(durations.next().unwrap_or(0));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &str, body: &[u8]) -> Vec<u8> {
        [&((body.len() + 8) as u32).to_be_bytes()[..], kind.as_bytes(), body].concat()
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// A plain MP4 of `frames` (each already length-prefixed NAL units), 100 units apart at
    /// 1000 a second, two to a chunk, its `moov` after its `mdat`.
    fn file(frames: &[Vec<u8>], sps: &[u8], pps: &[u8]) -> Vec<u8> {
        let ftyp = boxed("ftyp", b"isom\0\0\0\0");
        let mdat = boxed("mdat", &frames.concat());
        let mut at = (ftyp.len() + 8) as u32;
        let mut chunks = Vec::new();
        for pair in frames.chunks(2) {
            chunks.push(at);
            at += pair.iter().map(|f| f.len() as u32).sum::<u32>();
        }
        let n = frames.len() as u32;
        let avcc = [&[1, sps[1], sps[2], sps[3], 0xff, 0xe1][..], &(sps.len() as u16).to_be_bytes(), sps, &[1], &(pps.len() as u16).to_be_bytes(), pps].concat();
        let stbl = [
            boxed("stsd", &[words(&[0, 1]), boxed("avc1", &[&[0; 78][..], &boxed("avcC", &avcc)].concat())].concat()),
            boxed("stts", &words(&[0, 1, n, 100])),
            boxed("stsc", &words(&[0, 1, 1, 2, 1])),
            boxed("stsz", &[words(&[0, 0, n]), frames.iter().flat_map(|f| (f.len() as u32).to_be_bytes()).collect()].concat()),
            boxed("stco", &[words(&[0, chunks.len() as u32]), words(&chunks)].concat()),
        ]
        .concat();
        let mdhd = boxed("mdhd", &words(&[0, 0, 0, 1000, 100 * n, 0]));
        let moov = boxed("moov", &boxed("trak", &boxed("mdia", &[mdhd, boxed("minf", &boxed("stbl", &stbl))].concat())));
        [ftyp, mdat, moov].concat()
    }

    /// The whole way a canvas plays: fetched as one file, demuxed, decoded. A made-up clip
    /// from a local server.
    #[test]
    fn a_plain_clip_plays() {
        use openh264::formats::{RgbSliceU8, YUVBuffer};
        use std::io::{Read, Write};

        let mut encoder = openh264::encoder::Encoder::new().unwrap();
        let (mut frames, mut sps, mut pps) = (Vec::new(), Vec::new(), Vec::new());
        for shade in [40u8, 120, 200] {
            let rgb = vec![shade; 96 * 160 * 3];
            let stream = encoder.encode(&YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (96, 160)))).unwrap().to_vec();
            let mut frame = Vec::new();
            // Annex B to length-prefixed, with the parameter sets taken out.
            let starts: Vec<usize> = stream.windows(3).enumerate().filter(|(_, w)| *w == [0, 0, 1]).map(|(i, _)| i + 3).collect();
            for (i, &start) in starts.iter().enumerate() {
                let mut end = starts.get(i + 1).map_or(stream.len(), |next| next - 3);
                while stream[end - 1] == 0 {
                    end -= 1;
                }
                let nal = &stream[start..end];
                match nal[0] & 31 {
                    7 => sps = nal.to_vec(),
                    8 => pps = nal.to_vec(),
                    _ => frame.extend([&(nal.len() as u32).to_be_bytes()[..], nal].concat()),
                }
            }
            frames.push(frame);
        }
        let clip = file(&frames, &sps, &pps);

        let track = super::super::parse_track(find(&clip, &["moov"]).unwrap()).unwrap();
        let found = samples(&clip, &track);
        assert_eq!(found.iter().map(|s| (s.size, s.pts)).collect::<Vec<_>>(), frames.iter().zip([0.0, 0.1, 0.2]).map(|(f, t)| (f.len(), t)).collect::<Vec<_>>());
        assert!(found.iter().zip(&frames).all(|(s, f)| &clip[s.at..s.at + s.size] == f));
        assert!(samples(&clip[..40], &track).is_empty());

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/made-up.cnvs.mp4", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 2048]);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", clip.len());
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&clip).unwrap();
        });
        let mut player = super::super::Loop::start(url, reqwest::Client::builder().no_proxy().build().unwrap(), 96);
        let since = std::time::Instant::now();
        loop {
            if let Some(frame) = player.take_due(since.elapsed().as_secs_f64(), true) {
                assert_eq!(frame.image.size, [96, 160]);
                break;
            }
            assert!(!player.failed() && since.elapsed().as_secs() < 20, "no frame");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
