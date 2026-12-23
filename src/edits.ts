/** Video laid over the main picture, and removed / added pieces of audio. */
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { api, errText, newJobId } from "./lib/api";
import { codecName, primaryVideo, toMediaFile } from "./lib/media";
import { keyframeAtOrBefore, nearest, nextAfter, prevBefore } from "./lib/keyframes";
import type { AudioEdit, MediaFile, ProbeStream, Track, VideoInsert } from "./lib/types";
import { AUDIO_EXTENSIONS, MEDIA_EXTENSIONS, ensureAudioPrep, ensureWaveform } from "./controller";
import { t } from "./i18n";
import { checkpoint, commit, get, set, toast, wfKey } from "./store";

const MIN_LEN = 0.05;
let seq = 0;
const newId = (p: string) => `${p}${Date.now().toString(36)}${++seq}`;

/** Codecs that can be joined without re-encoding. */
const JOINABLE = new Set(["h264", "hevc", "vp8", "vp9", "av1", "mpeg2video", "mjpeg", "prores"]);

export const hasEdits = (s = get()) => s.inserts.length > 0 || s.audioEdits.length > 0;

async function loadFile(path: string): Promise<MediaFile | null> {
  const known = get().externals[path];
  if (known) return known;
  try {
    const file = toMediaFile(path, await api.probe(path));
    set({ externals: { ...get().externals, [path]: file } });
    return file;
  } catch (e) {
    toast(`${t("msg.probeFailed")}: ${errText(e)}`, "error", 8000);
    return null;
  }
}

// ---------------------------------------------------------------------------
// Video inserts
// ---------------------------------------------------------------------------

/** What prevents `ins` from being joined to the main video as is. */
function mismatch(main: ProbeStream, ins: ProbeStream): string[] {
  const out: string[] = [];
  const cmp = (label: string, a: unknown, b: unknown) => {
    if (a !== b) out.push(t("ins.differs", { what: label, a: String(b ?? "?"), b: String(a ?? "?") }));
  };
  cmp(t("ins.codec"), codecName(main.codec_name ?? ""), codecName(ins.codec_name ?? ""));
  cmp(t("ins.size"), `${main.width}×${main.height}`, `${ins.width}×${ins.height}`);
  cmp(t("ins.pixels"), main.pix_fmt, ins.pix_fmt);
  return out;
}

function insertLimits(ins: Pick<VideoInsert, "filePath" | "srcIn">) {
  return (get().externals[ins.filePath]?.duration ?? 0) - ins.srcIn;
}

/** Points where the main video can take over again: its keyframes and the end. */
function resumePoints(): number[] {
  const s = get();
  return [...Array.from(s.keyframes.times).filter((k) => k > 0), s.media!.duration];
}

const free = (id: string | null, start: number, end: number) =>
  !get().inserts.some((x) => x.id !== id && x.start < end - 0.001 && x.end > start + 0.001);

export async function pickInsert() {
  const path = await openDialog({
    multiple: false,
    filters: [{ name: "Video", extensions: MEDIA_EXTENSIONS.slice(0, 16) }, { name: "*", extensions: ["*"] }],
  });
  if (typeof path === "string") await addInsert(path);
}

/** Keyframes and a playable preview of an insert's file. */
export async function prepareInsertFile(path: string, streamIndex: number): Promise<boolean> {
  const file = await loadFile(path);
  if (!file) return false;
  const key = wfKey(path, streamIndex);
  if (get().insertFiles[key]) return true;
  let kfs: number[];
  try {
    kfs = (await api.scanKeyframes(newJobId("ik"), path, streamIndex, file.duration + file.startTime)).map((x) =>
      Math.max(0, x - file.startTime),
    );
  } catch (e) {
    toast(`${t("msg.kfScanFailed")}: ${errText(e)}`, "error");
    return false;
  }
  if (kfs.length === 0) {
    toast(t("msg.kfScanFailed"), "error");
    return false;
  }
  set({ insertFiles: { ...get().insertFiles, [key]: { kfs, url: null } } });
  void preparePreview(file, streamIndex, key, kfs);
  return true;
}

async function preparePreview(file: MediaFile, streamIndex: number, key: string, kfs: number[]) {
  const mode = get().preview.mode;
  const codec = file.streams.find((s) => s.index === streamIndex)?.codec_name ?? "";
  try {
    const direct = mode === "direct" && ["mp4", "m4v", "mov", "mkv", "webm"].includes(file.ext);
    const url = direct
      ? await api.mediaUrl(file.path)
      : (
          await api.prepareVideoPreview(
            newJobId("ip"),
            file.path,
            streamIndex,
            codec,
            mode === "transcode" ? "transcode" : "remux",
            file.duration,
          )
        ).url;
    set({ insertFiles: { ...get().insertFiles, [key]: { kfs, url } } });
  } catch (e) {
    toast(`${t("player.previewFailed")} (${errText(e)})`, "warn");
  }
}

export async function addInsert(path: string) {
  const s = get();
  const video = primaryVideo(s.tracks);
  if (!s.media || !video) return toast(t("ins.needVideo"), "warn");
  if (s.keyframes.status !== "ready") return toast(t("ins.wait"), "warn");
  const file = await loadFile(path);
  if (!file) return;
  const stream = file.streams.find((x) => x.codec_type === "video");
  const main = s.media.streams.find((x) => x.index === video.streamIndex)!;
  if (!stream) return toast(t("ins.noVideo", { name: file.name }), "warn");
  if (!JOINABLE.has(video.codec)) return toast(t("ins.codecNo", { codec: codecName(video.codec) }), "error", 9000);
  const why = mismatch(main, stream);
  if (why.length) return toast(`${t("ins.incompatible", { name: file.name })} ${why.join("; ")}`, "error", 12000);
  if (!(await prepareInsertFile(path, stream.index))) return;

  const srcIn = get().insertFiles[wfKey(path, stream.index)].kfs[0];
  const len = file.duration - srcIn;
  const pts = resumePoints();
  let start = get().currentTime;
  let end = keyframeAtOrBefore(pts, start + len);
  if (end === null || end < start + MIN_LEN) {
    // Shorter than the way to the next keyframe: line the end up instead.
    end = pts.find((p) => p > start + MIN_LEN) ?? s.media.duration;
    start = Math.max(0, end - len);
  }
  if (end - start < MIN_LEN) return toast(t("ins.noRoom"), "warn");
  if (!free(null, start, end)) {
    const next = Math.min(...get().inserts.filter((x) => x.start > start).map((x) => x.start));
    const e2 = isFinite(next) ? keyframeAtOrBefore(pts, next) : null;
    if (e2 === null || e2 < start + MIN_LEN || !free(null, start, e2)) return toast(t("ins.overlap"), "warn");
    end = e2;
  }
  const id = newId("v");
  commit({ inserts: [...get().inserts, { id, filePath: path, streamIndex: stream.index, start, end, srcIn }] });
  set({ activeEdit: id, audioSel: null, activeId: null });
  toast(t("ins.added", { name: file.name }), "success", 2600);
}

function patchInsert(id: string, patch: Partial<VideoInsert>) {
  set({ inserts: get().inserts.map((x) => (x.id === id ? { ...x, ...patch } : x)), dirty: true });
}

/** Keeps the length; the end lands on a keyframe of the main video. */
export function moveInsert(orig: VideoInsert, start: number) {
  const len = orig.end - orig.start;
  const end = nearest(resumePoints(), start + len);
  if (end === null || end - len < 0 || !free(orig.id, end - len, end)) return;
  patchInsert(orig.id, { start: end - len, end });
}

export function trimInsert(orig: VideoInsert, edge: "start" | "end", at: number) {
  const max = insertLimits(orig);
  if (edge === "start") {
    const start = Math.max(0, orig.end - max, Math.min(orig.end - MIN_LEN, at));
    if (free(orig.id, start, orig.end)) patchInsert(orig.id, { start });
    return;
  }
  const pts = resumePoints().filter((p) => p > orig.start + MIN_LEN && p <= orig.start + max + 0.01);
  const end = nearest(pts, at);
  if (end !== null && free(orig.id, orig.start, end)) patchInsert(orig.id, { end });
}

/** Moves the first shown frame of the insert to its previous / next keyframe. */
export function shiftInsertSource(id: string, dir: -1 | 1) {
  const ins = get().inserts.find((x) => x.id === id);
  if (!ins) return;
  const kfs = get().insertFiles[wfKey(ins.filePath, ins.streamIndex)]?.kfs ?? [];
  const srcIn = dir > 0 ? nextAfter(kfs, ins.srcIn) : prevBefore(kfs, ins.srcIn);
  if (srcIn === null) return;
  const max = insertLimits({ ...ins, srcIn });
  let end = ins.end;
  if (end - ins.start > max + 0.01) {
    const p = resumePoints().filter((x) => x > ins.start + MIN_LEN && x <= ins.start + max + 0.01);
    if (!p.length) return toast(t("ins.noRoom"), "warn", 2500);
    end = p[p.length - 1];
  }
  commit({ inserts: get().inserts.map((x) => (x.id === id ? { ...x, srcIn, end } : x)) });
}

// ---------------------------------------------------------------------------
// Audio regions
// ---------------------------------------------------------------------------

/** Formats we can produce matching silence for. */
function editable(tr: Track): boolean {
  if (tr.codec === "aac") return !tr.profile || tr.profile === "LC";
  return ["mp3", "opus", "ac3", "eac3", "mp2"].includes(tr.codec) || tr.codec.startsWith("pcm_");
}

function checkTrack(trackId: string): Track | null {
  const tr = get().tracks.find((x) => x.id === trackId);
  if (!tr) return null;
  if (editable(tr)) return tr;
  toast(t("aud.codecNo", { codec: `${codecName(tr.codec)} ${tr.profile ?? ""}`.trim() }), "error", 8000);
  return null;
}

/** Frees [start, end) on a track, trimming or splitting what is there. */
function carve(edits: AudioEdit[], trackId: string, start: number, end: number): AudioEdit[] {
  return edits.flatMap((e) => {
    if (e.trackId !== trackId || e.end <= start || e.start >= end) return [e];
    const parts: AudioEdit[] = [];
    if (start - e.start > MIN_LEN) parts.push({ ...e, end: start });
    if (e.end - end > MIN_LEN) {
      const clip = e.clip && { ...e.clip, srcIn: e.clip.srcIn + (end - e.start) };
      parts.push({ ...e, id: newId("a"), start: end, clip });
    }
    return parts;
  });
}

export function removeAudio() {
  const sel = get().audioSel;
  if (!sel || !checkTrack(sel.trackId)) return;
  const id = newId("a");
  const { trackId, start, end } = sel;
  commit({ audioEdits: [...carve(get().audioEdits, trackId, start, end), { id, trackId, start, end, clip: null }] });
  set({ audioSel: null, activeEdit: id, activeId: null });
}

/** Adds sound into the selected range, or at the playhead of `trackId`. */
export async function pickAudioClip(trackId?: string) {
  const s = get();
  const audio = s.tracks.filter((x) => x.kind === "audio");
  const id = trackId ?? s.audioSel?.trackId ?? (audio.find((x) => x.audible) ?? audio[0])?.id;
  if (!id) return toast(t("aud.noTrack"), "warn");
  if (!checkTrack(id)) return;
  const path = await openDialog({
    multiple: false,
    filters: [{ name: "Audio", extensions: AUDIO_EXTENSIONS }, { name: "*", extensions: ["*"] }],
  });
  if (typeof path === "string") await addAudioClip(path, id);
}

export async function addAudioClip(path: string, trackId: string) {
  const file = await loadFile(path);
  const s = get();
  if (!file || !s.media || !checkTrack(trackId)) return;
  const stream = file.streams.find((x) => x.codec_type === "audio");
  if (!stream) return toast(t("tracks.noAudioInFile", { name: file.name }), "warn");
  const sel = s.audioSel?.trackId === trackId ? s.audioSel : null;
  const start = sel ? sel.start : s.currentTime;
  const end = Math.min(sel ? sel.end : Infinity, start + file.duration, s.media.duration);
  if (end - start < MIN_LEN) return toast(t("aud.noRoom"), "warn");
  const id = newId("a");
  const clip = { filePath: path, streamIndex: stream.index, srcIn: 0 };
  commit({ audioEdits: [...carve(s.audioEdits, trackId, start, end), { id, trackId, start, end, clip }] });
  set({ audioSel: null, activeEdit: id, activeId: null });
  prepareClip(clip);
}

/** Pseudo track so clips share the waveform and playback caches of tracks. */
export function clipTrack(clip: NonNullable<AudioEdit["clip"]>): Track | null {
  const file = get().externals[clip.filePath];
  const st = file?.streams.find((x) => x.index === clip.streamIndex);
  if (!file || !st) return null;
  return {
    id: `clip:${clip.filePath}|${clip.streamIndex}`, kind: "audio", source: "external",
    filePath: file.path, fileName: file.name, streamIndex: st.index,
    codec: st.codec_name ?? "", codecLong: "", origLanguage: "", origTitle: "", language: "", title: "",
    enabled: true, audible: true, offset: 0, duration: file.duration, startTime: 0,
  };
}

export function prepareClip(clip: NonNullable<AudioEdit["clip"]>) {
  const tr = clipTrack(clip);
  if (!tr) return;
  ensureWaveform(tr);
  void ensureAudioPrep(tr);
}

export function changeAudioEdit(orig: AudioEdit, how: "move" | "start" | "end", delta: number) {
  const s = get();
  const total = s.media!.duration;
  const fileLen = orig.clip ? (s.externals[orig.clip.filePath]?.duration ?? 0) : Infinity;
  let { start, end, clip } = orig;
  if (how === "move") {
    const d = Math.max(-start, Math.min(total - end, delta));
    start += d;
    end += d;
  } else if (how === "start") {
    start = Math.max(0, clip ? orig.start - clip.srcIn : 0, Math.min(end - MIN_LEN, start + delta));
    if (clip) clip = { ...clip, srcIn: clip.srcIn + (start - orig.start) };
  } else {
    end = Math.min(total, start + fileLen - (clip?.srcIn ?? 0), Math.max(start + MIN_LEN, end + delta));
  }
  const clash = s.audioEdits.some(
    (e) => e.id !== orig.id && e.trackId === orig.trackId && e.start < end - 0.001 && e.end > start + 0.001,
  );
  if (clash) return;
  set({ audioEdits: s.audioEdits.map((e) => (e.id === orig.id ? { ...e, start, end, clip } : e)), dirty: true });
}

export function deleteEdit(id: string) {
  const s = get();
  commit({ inserts: s.inserts.filter((x) => x.id !== id), audioEdits: s.audioEdits.filter((x) => x.id !== id) });
  set({ activeEdit: null });
}

/** Delete key: the most specific selection wins. Returns false if nothing here was selected. */
export function deleteSelection(): boolean {
  const s = get();
  if (s.audioSel) removeAudio();
  else if (s.activeEdit) deleteEdit(s.activeEdit);
  else return false;
  return true;
}

export { checkpoint };
