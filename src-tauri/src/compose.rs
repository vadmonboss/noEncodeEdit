//! Fragments with edits: other videos laid over the picture and audio regions
//! removed or replaced. Every piece is a stream copy; pieces are cut exactly by
//! packet timestamps and joined with the concat demuxer (which re-inserts each
//! file's own H.264/HEVC parameter sets, so clips from other encoders decode).
//!
//! The only thing ever encoded is audio that has no original: silence in place
//! of a removed region, and added sound whose format differs from the track's.

use crate::ff::{command, progress_time, run_lines, ExportSpec, FfPaths, FragmentSpec, Job, TrackSpec};
use serde::Deserialize;
use std::path::{Path, PathBuf};

const EPS: f64 = 0.0015;
/// Input seeks land this much earlier; the surplus is dropped by timestamp.
const SEEK_BACK: f64 = 10.0;

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct InsertSpec {
    pub input: usize,
    pub stream_index: u32,
    /// Covered part of the timeline. `end` is a keyframe of the main video.
    pub start: f64,
    pub end: f64,
    /// Where the insert starts in its own file (a keyframe).
    pub src_in: f64,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AudioClipSpec {
    pub input: usize,
    pub stream_index: u32,
    pub src_in: f64,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AudioEditSpec {
    pub start: f64,
    pub end: f64,
    /// None = silence.
    #[serde(default)]
    pub clip: Option<AudioClipSpec>,
}

fn overlaps(a: f64, b: f64, s: f64, e: f64) -> bool {
    a < e - EPS && b > s + EPS
}

pub fn has_video(spec: &ExportSpec) -> bool {
    spec.tracks.iter().any(|t| t.kind == "video")
}

fn range(spec: &ExportSpec, frag: &FragmentSpec) -> (f64, f64) {
    let s = if has_video(spec) { frag.video_start.min(frag.start) } else { frag.start };
    (s.max(0.0), frag.end)
}

/// Joining parts that start in different videos needs the parameter sets in
/// the stream of every part, so all of them go through `build_video`.
fn joined(spec: &ExportSpec) -> bool {
    spec.merge_path.is_some() && has_video(spec) && !spec.inserts.is_empty()
}

pub fn needed(spec: &ExportSpec, frag: &FragmentSpec) -> bool {
    let (s, e) = range(spec, frag);
    joined(spec)
        || (has_video(spec) && spec.inserts.iter().any(|i| overlaps(i.start, i.end, s, e)))
        || spec.tracks.iter().any(|t| t.edits.iter().any(|x| overlaps(x.start, x.end, s, e)))
}

// ---------------------------------------------------------------------------
// Probing
// ---------------------------------------------------------------------------

fn is_avi(path: &str) -> bool {
    let l = path.to_ascii_lowercase();
    [".avi", ".divx", ".mpg", ".mpeg", ".vob"].iter().any(|e| l.ends_with(e))
}

fn start_time(paths: &FfPaths, path: &str) -> f64 {
    command(&paths.ffprobe)
        .args(["-v", "error", "-show_entries", "format=start_time", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(0.0)
}

/// Packet pts (relative to file start) in file order around `t`.
fn packets_near(paths: &FfPaths, path: &str, stream: u32, t: f64, before: f64, after: f64) -> Vec<f64> {
    let st = start_time(paths, path);
    let mut c = command(&paths.ffprobe);
    c.args(["-v", "error"]);
    if is_avi(path) {
        c.args(["-fflags", "+genpts"]);
    }
    let out = c
        .args(["-select_streams", &stream.to_string()])
        .args(["-read_intervals", &format!("{:.6}%{:.6}", (t + st - before).max(0.0), t + st + after)])
        .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
        .arg(path)
        .output();
    out.map(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
            .map(|p| p - st)
            .collect()
    })
    .unwrap_or_default()
}

/// Latest point <= `t` where the stream can stop without losing a reference:
/// everything stored before it is also shown before it.
fn clean_cut(pts: &[f64], t: f64) -> Option<f64> {
    let mut suffix_min = f64::INFINITY;
    let mut mins = vec![0.0; pts.len()];
    for i in (0..pts.len()).rev() {
        suffix_min = suffix_min.min(pts[i]);
        mins[i] = suffix_min;
    }
    let mut prefix_max = f64::NEG_INFINITY;
    let mut best = None;
    for i in 0..pts.len() {
        if i > 0 && prefix_max < mins[i] && mins[i] <= t + EPS {
            best = Some(mins[i]);
        }
        prefix_max = prefix_max.max(pts[i]);
    }
    // Everything ends before `t`: nothing has to be cut off.
    if prefix_max < t - EPS {
        return Some(t);
    }
    best
}

fn video_cut(paths: &FfPaths, path: &str, stream: u32, from: f64, t: f64) -> f64 {
    let c = clean_cut(&packets_near(paths, path, stream, t, 1.0, 1.0), t).unwrap_or(t);
    if c > from + EPS { c } else { t }
}

/// Packet boundary nearest to `t`, so audio pieces join without a gap.
fn audio_grid(paths: &FfPaths, path: &str, stream: u32, t: f64) -> f64 {
    packets_near(paths, path, stream, t, 0.5, 0.5)
        .into_iter()
        .min_by(|a, b| (a - t).abs().total_cmp(&(b - t).abs()))
        .filter(|p| (p - t).abs() < 0.2)
        .unwrap_or(t)
}

#[derive(Clone, Debug, PartialEq)]
struct AudioFormat {
    codec: String,
    profile: String,
    rate: u32,
    channels: u32,
    layout: String,
    bit_rate: u64,
}

fn stream_json(paths: &FfPaths, path: &str, stream: u32) -> Result<serde_json::Value, String> {
    crate::ff::probe(paths, path)?["streams"]
        .as_array()
        .and_then(|a| a.iter().find(|s| s["index"].as_u64() == Some(stream as u64)).cloned())
        .ok_or_else(|| format!("{path}: stream {stream} not found"))
}

fn audio_format(paths: &FfPaths, path: &str, stream: u32) -> Result<AudioFormat, String> {
    let s = stream_json(paths, path, stream)?;
    let text = |k: &str| s[k].as_str().unwrap_or("").to_string();
    Ok(AudioFormat {
        codec: text("codec_name"),
        profile: text("profile"),
        rate: text("sample_rate").parse().unwrap_or(48000),
        channels: s["channels"].as_u64().unwrap_or(2) as u32,
        layout: text("channel_layout"),
        bit_rate: text("bit_rate").parse().unwrap_or(0),
    })
}

/// Encoder able to produce packets that fit into an existing track.
fn encoder(f: &AudioFormat) -> Result<String, String> {
    let e = match f.codec.as_str() {
        "aac" if f.profile.is_empty() || f.profile == "LC" => "aac",
        "mp3" => "libmp3lame",
        "opus" => "libopus",
        "ac3" => "ac3",
        "eac3" => "eac3",
        "mp2" => "mp2",
        c if c.starts_with("pcm_") => c,
        c => {
            return Err(format!(
                "Куски звука нельзя менять в дорожке {c} {p} / Audio regions can't be edited in {c} {p} tracks",
                p = f.profile
            ))
        }
    };
    Ok(e.to_string())
}

// ---------------------------------------------------------------------------
// Extracting pieces
// ---------------------------------------------------------------------------

fn n(v: f64) -> String {
    format!("{v:.6}")
}

fn base_cmd(paths: &FfPaths) -> std::process::Command {
    let mut c = command(&paths.ffmpeg);
    c.args(["-hide_banner", "-nostdin", "-y", "-v", "error", "-progress", "pipe:1", "-nostats"]);
    c
}

/// Bitstream filter keeping only packets shown in [a, b) (output time).
fn keep(a: f64, b: f64) -> String {
    format!("noise=drop='lt(pts*tb\\,{})+gte(pts*tb\\,{})'", n(a - EPS), n(b - EPS))
}

/// Copies packets shown in [a, b) of one stream into `out`.
#[allow(clippy::too_many_arguments)]
fn copy_piece(
    paths: &FfPaths, job: &Job, path: &str, stream: u32, a: f64, b: f64, video: Option<&str>, out: &Path,
    on_time: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let seek = (a - SEEK_BACK).max(0.0);
    // concat restores in-stream parameter sets for H.264 only; HEVC needs help.
    let hevc = video == Some("hevc");
    let mut c = base_cmd(paths);
    if is_avi(path) {
        c.args(["-fflags", "+genpts"]);
    }
    if seek > 0.0 {
        c.args(["-ss", &n(seek)]);
    }
    // Absolute timestamps: for MPEG-TS ffmpeg otherwise counts from the first
    // *mapped* stream, which is not the file start our times refer to.
    let st = start_time(paths, path);
    c.arg("-copyts").arg("-i").arg(path);
    c.args(["-map", &format!("0:{stream}"), "-c", "copy", "-t", &n(b + st + 0.5)]);
    let filter = keep(a + st, b + st) + if hevc { ",hevc_mp4toannexb" } else { "" };
    c.args([if video.is_some() { "-bsf:v" } else { "-bsf:a" }, &filter]);
    c.args(["-map_metadata", "-1", "-avoid_negative_ts", "make_zero"]);
    let format = match video {
        Some(_) if hevc => "mpegts",
        Some(_) => "matroska",
        None => "nut",
    };
    c.args(["-f", format]).arg(out);
    run_lines(job, c, |l| {
        if let Some(t) = progress_time(l) {
            on_time((t - a - st).clamp(0.0, b - a));
        }
    })
    .map(|_| ())
}

/// Encodes `len` seconds in the track's format: a clip, or silence.
fn encode_piece(
    paths: &FfPaths, job: &Job, fmt: &AudioFormat, clip: Option<(&str, u32, f64)>, len: f64, out: &Path,
) -> Result<(), String> {
    let enc = encoder(fmt)?;
    let layout = if fmt.layout.is_empty() { format!("{}c", fmt.channels) } else { fmt.layout.clone() };
    let mut c = base_cmd(paths);
    let mut filter = format!("aresample={}:async=1:first_pts=0,aformat=channel_layouts={layout},apad", fmt.rate);
    match clip {
        Some((path, stream, at)) => {
            if at > 0.0 {
                c.args(["-ss", &n(at)]);
            }
            c.args(["-t", &n(len)]).arg("-i").arg(path).args(["-map", &format!("0:{stream}")]);
        }
        None => {
            c.args(["-f", "lavfi", "-i", &format!("anullsrc=r={}:cl={layout}", fmt.rate)]);
            filter = "anull".into();
        }
    }
    c.args(["-vn", "-sn", "-dn", "-af", &filter, "-c:a", &enc]);
    if !enc.starts_with("pcm_") {
        c.args(["-b:a", &if fmt.bit_rate > 32_000 { fmt.bit_rate } else { 192_000 }.to_string()]);
    }
    // The encoder's priming packet has a negative pts and would overlap.
    c.args(["-t", &n(len + 0.2), "-bsf:a", &keep(0.0, len)]);
    c.args(["-map_metadata", "-1", "-f", "nut"]).arg(out);
    run_lines(job, c, |_| {}).map(|_| ())
}

struct Piece {
    file: PathBuf,
    at: f64,
}

fn write_list(pieces: &[Piece], end: f64, out: &Path) -> Result<(), String> {
    let mut s = String::from("ffconcat version 1.0\n");
    for (i, p) in pieces.iter().enumerate() {
        let next = pieces.get(i + 1).map(|x| x.at).unwrap_or(end);
        s.push_str(&format!(
            "file '{}'\nduration {:.6}\n",
            p.file.to_string_lossy().replace('\'', "'\\''"),
            next - p.at
        ));
    }
    std::fs::write(out, s).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Tracks
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn build_video(
    paths: &FfPaths, job: &Job, spec: &ExportSpec, track: &TrackSpec, s: f64, e: f64, dir: &Path,
    progress: &mut dyn FnMut(f64),
) -> Result<Option<PathBuf>, String> {
    let mut inserts: Vec<_> = spec.inserts.iter().filter(|i| overlaps(i.start, i.end, s, e)).collect();
    // Untouched video goes straight from the source into the final file, except
    // from MPEG-TS, where only `copy_piece` cuts at the exact keyframe.
    if inserts.is_empty() && !joined(spec) && !(spec.combined_seek && s > EPS) {
        return Ok(None);
    }
    inserts.sort_by(|a, b| a.start.total_cmp(&b.start));

    let main = spec.inputs[0].as_str();
    let codec = stream_json(paths, main, track.stream_index)?["codec_name"].as_str().unwrap_or("").to_string();
    let mut pieces: Vec<Piece> = Vec::new();
    let mut pos = s;
    let mut copy = |path: &str, stream: u32, a: f64, b: f64, at: f64| -> Result<(), String> {
        let file = dir.join(format!("v{:03}.mkv", pieces.len()));
        copy_piece(paths, job, path, stream, a, b, Some(&codec), &file, &mut |t| progress(at - s + t))?;
        pieces.push(Piece { file, at });
        Ok(())
    };
    for i in inserts {
        let (a, b) = (i.start.max(s), i.end.min(e));
        let src = i.src_in + (a - i.start);
        let mut at = a;
        if a > pos + EPS {
            // The insert takes over at the clean boundary, a frame or two early
            // at most, instead of leaving a hole.
            at = video_cut(paths, main, track.stream_index, pos, a);
            copy(main, track.stream_index, pos, at, pos)?;
        }
        let file = spec.inputs[i.input].as_str();
        let stop = video_cut(paths, file, i.stream_index, src, src + (b - at));
        copy(file, i.stream_index, src, stop, at)?;
        pos = b;
    }
    if e > pos + 0.02 {
        let stop = video_cut(paths, main, track.stream_index, pos, e);
        copy(main, track.stream_index, pos, stop, pos)?;
    }
    let list = dir.join("video.txt");
    write_list(&pieces, e, &list)?;
    Ok(Some(list))
}

fn build_audio(
    paths: &FfPaths, job: &Job, spec: &ExportSpec, track: &TrackSpec, s: f64, e: f64, dir: &Path, no: usize,
) -> Result<(PathBuf, f64), String> {
    let path = spec.inputs[track.input].as_str();
    let off = if track.input == 0 { 0.0 } else { track.offset };
    let snap = |t: f64| audio_grid(paths, path, track.stream_index, t - off) + off;

    let mut edits: Vec<_> = track.edits.iter().filter(|x| overlaps(x.start, x.end, s, e)).collect();
    edits.sort_by(|a, b| a.start.total_cmp(&b.start));
    let fmt = if edits.is_empty() { None } else { Some(audio_format(paths, path, track.stream_index)?) };

    let mut pieces: Vec<Piece> = Vec::new();
    let original = |a: f64, b: f64, pieces: &mut Vec<Piece>| -> Result<(), String> {
        // External sound may start after or end before this range.
        let from = a.max(off);
        if b - from < 0.01 {
            return Ok(());
        }
        let at = snap(from);
        let file = dir.join(format!("a{no}_{:03}.nut", pieces.len()));
        copy_piece(paths, job, path, track.stream_index, at - off, b - off, None, &file, &mut |_| {})?;
        // Nothing but a header means the file ended earlier.
        if std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0) > 1200 {
            pieces.push(Piece { file, at });
        }
        Ok(())
    };

    let mut pos = s;
    for x in edits {
        let a = if x.start <= s + EPS { s } else { snap(x.start) }.max(pos);
        let b = if x.end >= e - EPS { e } else { snap(x.end) };
        if b <= a + EPS {
            continue;
        }
        original(pos, a, &mut pieces)?;
        let fmt = fmt.as_ref().unwrap();
        let file = dir.join(format!("a{no}_{:03}e.nut", pieces.len()));
        match &x.clip {
            None => encode_piece(paths, job, fmt, None, b - a, &file)?,
            Some(c) => {
                let src = spec.inputs[c.input].as_str();
                let at = (c.src_in + (a - x.start)).max(0.0);
                let other = audio_format(paths, src, c.stream_index)?;
                let same = AudioFormat { bit_rate: fmt.bit_rate, layout: fmt.layout.clone(), ..other.clone() } == *fmt;
                if same {
                    let at = audio_grid(paths, src, c.stream_index, at);
                    copy_piece(paths, job, src, c.stream_index, at, at + (b - a), None, &file, &mut |_| {})?;
                } else {
                    encode_piece(paths, job, fmt, Some((src, c.stream_index, at)), b - a, &file)?;
                }
            }
        }
        pieces.push(Piece { file, at: a });
        pos = b;
    }
    original(pos, e, &mut pieces)?;
    if pieces.is_empty() {
        return Err("В этом диапазоне нет звука / No audio in this range".into());
    }
    let first = pieces[0].at;
    let list = dir.join(format!("audio{no}.txt"));
    write_list(&pieces, e, &list)?;
    Ok((list, first - s))
}

// ---------------------------------------------------------------------------
// Final mux
// ---------------------------------------------------------------------------

pub fn export_fragment(
    paths: &FfPaths, job: &Job, spec: &ExportSpec, frag: &FragmentSpec, out: &Path, on_progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let dir = out.parent().unwrap_or(Path::new(".")).join(format!(
        ".noEncodeEdit-edit-{}-{:.0}",
        std::process::id(),
        frag.start * 1000.0
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let res = mux(paths, job, spec, frag, out, &dir, on_progress);
    let _ = std::fs::remove_dir_all(&dir);
    res
}

fn mux(
    paths: &FfPaths, job: &Job, spec: &ExportSpec, frag: &FragmentSpec, out: &Path, dir: &Path,
    on_progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let (s, e) = range(spec, frag);
    let len = e - s;
    let seek = (s - SEEK_BACK).max(0.0);
    let mp4 = matches!(spec.format.as_str(), "mp4" | "mov" | "ipod");

    let mut c = base_cmd(paths);
    // Input 0 is the source: untouched video and subtitles come straight from it.
    if spec.genpts {
        c.args(["-fflags", "+genpts"]);
    }
    if seek > 0.0 {
        c.args(["-ss", &n(seek)]);
    }
    c.args(["-itsoffset", &n(seek - s)]).arg("-i").arg(&spec.inputs[0]);

    let mut maps: Vec<String> = Vec::new();
    let mut extra: Vec<String> = Vec::new();
    let mut inputs = 1usize;
    let mut first_video = true;
    for (o, t) in spec.tracks.iter().enumerate() {
        let list = match t.kind.as_str() {
            "video" if first_video => {
                first_video = false;
                let l = build_video(paths, job, spec, t, s, e, dir, &mut |d| on_progress(0.5 * (d / len).clamp(0.0, 1.0)))?;
                if l.is_some() && mp4 {
                    let codec = stream_json(paths, &spec.inputs[0], t.stream_index)?;
                    if codec["codec_name"] == "hevc" {
                        // hvc1 forbids in-stream parameter sets, which inserts need.
                        extra.extend([format!("-tag:{o}"), "hev1".into()]);
                    }
                }
                l.map(|l| (l, 0.0))
            }
            "audio" => Some(build_audio(paths, job, spec, t, s, e, dir, o)?),
            _ => None,
        };
        match list {
            Some((l, delay)) => {
                c.args(["-itsoffset", &n(delay), "-f", "concat", "-safe", "0", "-i"]).arg(l);
                maps.extend(["-map".into(), format!("{inputs}:0")]);
                // Pieces start on keyframes; don't wait for a flag TS may lose.
                extra.push(format!("-copyinkf:{o}"));
                inputs += 1;
            }
            None => {
                maps.extend(["-map".into(), format!("0:{}", t.stream_index)]);
                extra.extend([format!("-bsf:{o}"), keep(0.0, len)]);
            }
        }
        if t.input == 0 {
            extra.extend([format!("-map_metadata:s:{o}"), format!("0:s:{}", t.stream_index)]);
        }
        if let Some(l) = t.language.as_ref().filter(|x| !x.trim().is_empty()) {
            extra.extend([format!("-metadata:s:{o}"), format!("language={}", l.trim())]);
        }
        if let Some(x) = &t.title {
            extra.extend([format!("-metadata:s:{o}"), format!("title={}", x.trim())]);
        }
        if t.kind == "audio" {
            extra.extend([format!("-disposition:{o}"), if t.default { "default" } else { "0" }.into()]);
        }
    }
    c.args(&maps).args(["-c", "copy", "-t", &n(len), "-map_metadata", "0", "-map_chapters", "-1"]);
    c.args(&extra).args(["-avoid_negative_ts", "make_zero"]);
    if spec.faststart && mp4 {
        c.args(["-movflags", "+faststart"]);
    }
    c.args(["-f", &spec.format]).arg(out);
    run_lines(job, c, |l| {
        if let Some(t) = progress_time(l) {
            on_progress(0.5 + 0.5 * (t / len).clamp(0.0, 1.0));
        }
    })
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::process::Command;

    #[test]
    fn cut_never_splits_a_b_frame_group() {
        // Decode order: I0 P4 B2 B1 B3 | P8 B6 B5 B7
        let pts = [0.0, 4.0, 2.0, 1.0, 3.0, 8.0, 6.0, 5.0, 7.0];
        assert_eq!(clean_cut(&pts, 7.0), Some(5.0));
        assert_eq!(clean_cut(&pts, 5.0), Some(5.0));
        assert_eq!(clean_cut(&pts, 4.0), Some(1.0));
        assert_eq!(clean_cut(&pts, 20.0), Some(20.0));
    }

    fn run(paths: &FfPaths, args: &[&str], dir: &Path) -> Vec<u8> {
        let o = Command::new(&paths.ffmpeg)
            .args(["-hide_banner", "-v", "error", "-y"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr).to_string();
        assert!(o.status.success() && err.is_empty(), "{args:?}\n{err}");
        o.stdout
    }

    fn frames(paths: &FfPaths, file: &str, dir: &Path) -> Vec<(f64, String)> {
        let args = ["-i", file, "-map", "0:v", "-fps_mode", "passthrough", "-enc_time_base", "1:90000", "-f", "framemd5", "-"];
        String::from_utf8(run(paths, &args, dir))
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| {
                let f: Vec<&str> = l.split(',').map(str::trim).collect();
                (f[2].parse::<f64>().unwrap() / 90000.0, f[5].to_string())
            })
            .collect()
    }

    /// (loudness, frequency) of a slice of an audio track.
    fn tone(paths: &FfPaths, file: &str, track: usize, at: f64, dir: &Path) -> (f64, f64) {
        let map = format!("0:a:{track}");
        let af = format!("aresample=48000:async=1:first_pts=0,atrim={at}:{}", at + 0.4);
        let raw = run(paths, &["-i", file, "-map", &map, "-af", &af, "-ac", "1", "-f", "s16le", "-"], dir);
        let v: Vec<f64> = raw.chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f64).collect();
        let rms = (v.iter().map(|x| x * x).sum::<f64>() / v.len() as f64).sqrt();
        let cross = v.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        (rms, cross as f64 / (v.len() as f64 / 48000.0))
    }

    fn scenario(name: &str, venc: &[&str], aenc: &str, src_ext: &str, out_ext: &str, format: &str) {
        let paths = crate::ff::locate(None);
        let dir = std::env::temp_dir().join(format!("nee-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (main, ins) = (format!("main.{src_ext}"), "вставка 'a'.mp4");
        let g60 = ["-g", "60", "-keyint_min", "60", "-pix_fmt", "yuv420p"];
        let mut a = vec!["-f", "lavfi", "-i", "testsrc2=s=320x180:r=30:d=20", "-f", "lavfi", "-i", "sine=440:r=48000:d=20"];
        a.extend(["-map", "0", "-map", "1", "-map", "1"]);
        a.extend(venc);
        a.extend(g60);
        a.extend(["-c:a", aenc, "-ac", "2", main.as_str()]);
        run(&paths, &a, &dir);
        let mut a = vec!["-f", "lavfi", "-i", "testsrc=s=320x180:r=30:d=12"];
        a.extend(venc);
        // Different encoder settings, so different parameter sets.
        a.extend(["-preset", "ultrafast", "-g", "30", "-pix_fmt", "yuv420p", ins]);
        run(&paths, &a, &dir);
        run(&paths, &["-f", "lavfi", "-i", "sine=1000:r=44100:d=10", "-c:a", "libmp3lame", "clip.mp3"], &dir);

        let full = |f: &str| dir.join(f).to_string_lossy().to_string();
        let out = dir.join(format!("out.{out_ext}"));
        // Like the app, cut at real keyframes (MPEG-TS video starts late).
        let d = packets_near(&paths, &full(&main), 0, 0.0, 5.0, 0.5)[0];
        let spec: ExportSpec = serde_json::from_value(serde_json::json!({
            "inputs": [full(&main), full(ins), full("clip.mp3")],
            "tracks": [
                {"input": 0, "streamIndex": 0, "kind": "video"},
                {"input": 0, "streamIndex": 1, "kind": "audio", "default": true, "edits": [
                    {"start": 4.0, "end": 6.0},
                    {"start": 9.0, "end": 11.0, "clip": {"input": 2, "streamIndex": 0, "srcIn": 1.0}}]},
                {"input": 0, "streamIndex": 2, "kind": "audio"}],
            "fragments": [{"start": 2.0 + d, "end": 16.0 + d, "videoStart": 2.0 + d, "outPath": out.to_string_lossy()}],
            "inserts": [{"input": 1, "streamIndex": 0, "start": 5.0 + d, "end": 8.0 + d, "srcIn": 3.0}],
            "format": format, "combinedSeek": src_ext == "ts"
        }))
        .unwrap();
        crate::ff::export(&paths, &Job::default(), &spec, |_| {}).unwrap();

        let (m, i) = (frames(&paths, &main, &dir), frames(&paths, ins, &dir));
        let o = frames(&paths, &format!("out.{out_ext}"), &dir);
        let mains: HashSet<_> = m.iter().map(|x| &x.1).collect();
        let t0 = o[0].0;
        assert!((o.len() as i64 - 420).abs() <= 8, "{name}: {} frames", o.len());
        for w in o.windows(2) {
            let d = w[1].0 - w[0].0;
            assert!(d > 0.02 && d < 0.2, "{name}: step {d} at {}", w[0].0);
        }
        for (pts, h) in &o {
            let t = pts - t0 + 2.0;
            let k = (t * 30.0).round() as usize;
            if (5.0..7.99).contains(&t) {
                assert!(!mains.contains(h), "{name}: main visible at {t}");
                let near = (((t - 5.0 + 3.0) * 30.0).round() as usize).saturating_sub(4);
                assert!(i[near..near + 10].iter().any(|x| &x.1 == h), "{name}: insert frame broken at {t}");
            } else if t < 4.8 || t >= 8.0 {
                assert!(m[k.saturating_sub(1)..(k + 2).min(m.len())].iter().any(|x| &x.1 == h), "{name}: frame changed at {t}");
            }
        }
        let f = format!("out.{out_ext}");
        for (track, at, freq) in [(0, 1.0, 440.0), (0, 2.8, 0.0), (0, 5.0, 440.0), (0, 8.0, 1000.0), (0, 10.0, 440.0), (1, 2.8, 440.0)] {
            let (rms, hz) = tone(&paths, &f, track, at, &dir);
            if freq == 0.0 {
                assert!(rms < 5.0, "{name}: not silent, rms {rms}");
            } else {
                assert!((hz - freq).abs() < 15.0 && rms > 500.0, "{name}: {hz} Hz at {at}, rms {rms}");
            }
        }

        // Montage whose second part begins inside the insert.
        let joined = format!("joined.{out_ext}");
        let mut m2 = spec.clone();
        m2.merge_path = Some(full(&joined));
        m2.fragments = vec![frag(0.0, 2.0), frag(5.0, 9.0), frag(12.0, 14.0)];
        m2.fragments.iter_mut().for_each(|f| {
            f.start += d;
            f.video_start += d;
            f.end += d;
        });
        crate::ff::export(&paths, &Job::default(), &m2, |_| {}).unwrap();
        let j = frames(&paths, &joined, &dir);
        assert!((j.len() as i64 - 240).abs() <= 8, "{name}: joined {} frames", j.len());
        let known: HashSet<_> = m.iter().chain(&i).map(|x| &x.1).collect();
        assert!(j.iter().all(|x| known.contains(&x.1)), "{name}: broken frame in montage");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn frag(start: f64, end: f64) -> FragmentSpec {
        FragmentSpec { start, end, video_start: start, out_path: String::new(), seek_margin: 0.2 }
    }

    const X264: &[&str] = &["-c:v", "libx264", "-bf", "3", "-sc_threshold", "0"];
    const X265: &[&str] = &["-c:v", "libx265", "-x265-params", "log-level=none:scenecut=0"];

    #[test]
    fn h264_aac_mkv_to_mp4() {
        scenario("h264mp4", X264, "aac", "mkv", "mp4", "mp4");
    }
    #[test]
    fn h264_aac_mp4_to_mkv() {
        scenario("h264mkv", X264, "aac", "mp4", "mkv", "matroska");
    }
    #[test]
    fn hevc_opus_mkv() {
        scenario("hevcmkv", X265, "libopus", "mkv", "mkv", "matroska");
    }
    #[test]
    fn hevc_ac3_ts_to_mp4() {
        scenario("hevcts", X265, "ac3", "ts", "mp4", "mp4");
    }
}
