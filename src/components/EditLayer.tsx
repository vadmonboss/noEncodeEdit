import { ChevronLeft, ChevronRight, Film, Music2, Trash2, Undo2, VolumeX, X } from "lucide-react";
import { memo, useEffect, useRef } from "react";
import { checkpoint, get, set, useStore, wfKey } from "../store";
import { useT } from "../i18n";
import {
  changeAudioEdit,
  deleteEdit,
  moveInsert,
  pickAudioClip,
  removeAudio,
  shiftInsertSource,
  trimInsert,
} from "../edits";
import { fmt } from "../controller";
import { engine } from "../engine";
import type { AudioEdit, Track, VideoInsert } from "../lib/types";
import { baseName } from "../lib/media";
import { drawWave, setupCanvas, useColors } from "./Timeline";

interface View {
  start: number;
  pps: number;
}

/** Pointer drag reporting the distance in seconds; one undo step per drag. */
function drag(e: React.PointerEvent, onMove: (dt: number, ev: PointerEvent) => void, onClick?: () => void) {
  if (e.button !== 0) return;
  e.stopPropagation();
  e.preventDefault();
  const el = e.currentTarget as HTMLElement;
  el.setPointerCapture(e.pointerId);
  const x0 = e.clientX;
  let moved = false;
  const move = (ev: PointerEvent) => {
    if (!moved && Math.abs(ev.clientX - x0) < 3) return;
    if (!moved) checkpoint();
    moved = true;
    onMove((ev.clientX - x0) / get().view.pps, ev);
  };
  const up = () => {
    el.removeEventListener("pointermove", move);
    el.removeEventListener("pointerup", up);
    el.removeEventListener("pointercancel", up);
    if (!moved) onClick?.();
  };
  el.addEventListener("pointermove", move);
  el.addEventListener("pointerup", up);
  el.addEventListener("pointercancel", up);
}

const select = (id: string) => set({ activeEdit: id, audioSel: null, activeId: null });

// ---------------------------------------------------------------------------
// Video inserts
// ---------------------------------------------------------------------------

export function InsertLane({ view }: { view: View }) {
  const inserts = useStore((s) => s.inserts);
  const active = useStore((s) => s.activeEdit);
  return (
    <div className="lane insert">
      {inserts.map((i) => (
        <InsertBlock key={i.id} ins={i} view={view} active={i.id === active} />
      ))}
    </div>
  );
}

function InsertBlock({ ins, view, active }: { ins: VideoInsert; view: View; active: boolean }) {
  const tr = useT();
  const name = baseName(ins.filePath);
  const edge = (which: "start" | "end") => (e: React.PointerEvent) => {
    select(ins.id);
    engine.pause();
    drag(e, (dt) => {
      trimInsert(ins, which, (which === "start" ? ins.start : ins.end) + dt);
      const now = get().inserts.find((x) => x.id === ins.id);
      if (now) engine.seek(which === "start" ? now.start : Math.max(now.start, now.end - 0.04));
    });
  };
  return (
    <div
      className={`block insert ${active ? "active" : ""}`}
      style={{ left: (ins.start - view.start) * view.pps, width: Math.max(4, (ins.end - ins.start) * view.pps) }}
      title={tr("ins.moveTitle", { name })}
      onPointerDown={(e) => {
        select(ins.id);
        drag(e, (dt) => moveInsert(ins, ins.start + dt), () => engine.seek(ins.start));
      }}
    >
      <Film size={13} />
      <span>{name}</span>
      <div className="edge l" onPointerDown={edge("start")} />
      <div className="edge r" onPointerDown={edge("end")} />
    </div>
  );
}

// ---------------------------------------------------------------------------
// Audio regions
// ---------------------------------------------------------------------------

export function AudioRegions({ track, view, width }: { track: Track; view: View; width: number }) {
  const edits = useStore((s) => s.audioEdits);
  const sel = useStore((s) => (s.audioSel?.trackId === track.id ? s.audioSel : null));
  const active = useStore((s) => s.activeEdit);
  return (
    <>
      {edits
        .filter((e) => e.trackId === track.id)
        .map((e) => (
          <AudioBlock key={e.id} edit={e} view={view} width={width} active={e.id === active} />
        ))}
      {sel && (
        <div
          className="audio-sel"
          style={{ left: (sel.start - view.start) * view.pps, width: (sel.end - sel.start) * view.pps }}
        />
      )}
    </>
  );
}

const AudioBlock = memo(function AudioBlock({
  edit, view, width, active,
}: {
  edit: AudioEdit; view: View; width: number; active: boolean;
}) {
  const tr = useT();
  const ref = useRef<HTMLCanvasElement>(null);
  const colors = useColors();
  const { clip } = edit;
  const wave = useStore((s) => (clip ? s.waveforms[wfKey(clip.filePath, clip.streamIndex)] : undefined));

  // The canvas covers only the visible part, so zooming in never makes it huge.
  const left = (edit.start - view.start) * view.pps;
  const w = Math.max(4, (edit.end - edit.start) * view.pps);
  const from = Math.max(0, -left);
  const shown = Math.max(0, Math.min(w, width - left) - from);
  useEffect(() => {
    const c = ref.current;
    const ctx = c && clip && setupCanvas(c);
    if (!ctx || !wave) return;
    const start = clip.srcIn + from / view.pps;
    drawWave(ctx, c.clientWidth, c.clientHeight, { start, pps: view.pps }, 0, wave, colors.clip);
  }, [clip, wave, wave?.length, view, from, shown, colors]);

  const change = (how: "move" | "start" | "end") => (e: React.PointerEvent) => {
    select(edit.id);
    drag(e, (dt) => changeAudioEdit(edit, how, dt), () => engine.seek(edit.start));
  };
  return (
    <div
      className={`block ${clip ? "clip" : "cut"} ${active ? "active" : ""}`}
      style={{ left, width: w }}
      title={clip ? baseName(clip.filePath) : tr("aud.removed")}
      onPointerDown={change("move")}
    >
      {clip && <canvas ref={ref} style={{ left: from, width: shown }} />}
      {clip ? <Music2 size={12} /> : <VolumeX size={12} />}
      <span>{clip ? baseName(clip.filePath) : tr("aud.removed")}</span>
      <div className="edge l" onPointerDown={change("start")} />
      <div className="edge r" onPointerDown={change("end")} />
    </div>
  );
});

/** Drag selects a range on an audio lane; a plain click seeks. */
export function startAudioSelection(e: React.PointerEvent, track: Track, timeAt: (x: number) => number) {
  const t0 = timeAt(e.clientX);
  const el = e.currentTarget as HTMLElement;
  if (e.button !== 0) return;
  e.stopPropagation();
  e.preventDefault();
  el.setPointerCapture(e.pointerId);
  const x0 = e.clientX;
  let moved = false;
  const move = (ev: PointerEvent) => {
    if (!moved && Math.abs(ev.clientX - x0) < 4) return;
    moved = true;
    const t = timeAt(ev.clientX);
    set({
      audioSel: { trackId: track.id, start: Math.min(t0, t), end: Math.max(t0, t) },
      activeEdit: null,
      activeId: null,
    });
  };
  const up = () => {
    el.removeEventListener("pointermove", move);
    el.removeEventListener("pointerup", up);
    if (!moved) {
      set({ audioSel: null, activeEdit: null });
      engine.seek(t0);
    }
  };
  el.addEventListener("pointermove", move);
  el.addEventListener("pointerup", up);
}

// ---------------------------------------------------------------------------
// Actions for whatever is selected
// ---------------------------------------------------------------------------

export function EditBar() {
  const tr = useT();
  const sel = useStore((s) => s.audioSel);
  const active = useStore((s) => s.activeEdit);
  const ins = useStore((s) => s.inserts.find((x) => x.id === active));
  const aud = useStore((s) => s.audioEdits.find((x) => x.id === active));

  if (sel) {
    return (
      <div className="edit-bar">
        <span className="mono">
          {fmt(sel.start)} – {fmt(sel.end)}
        </span>
        <button className="btn btn-soft btn-sm" onClick={removeAudio}>
          <VolumeX size={14} />
          {tr("aud.remove")}
        </button>
        <button className="btn btn-soft btn-sm" onClick={() => void pickAudioClip()}>
          <Music2 size={14} />
          {tr("aud.add")}
        </button>
        <button className="icon-btn sm" onClick={() => set({ audioSel: null })}>
          <X size={14} />
        </button>
      </div>
    );
  }
  if (ins) {
    return (
      <div className="edit-bar">
        <span className="nm">{baseName(ins.filePath)}</span>
        <button className="icon-btn sm" title={tr("ins.prev")} onClick={() => shiftInsertSource(ins.id, -1)}>
          <ChevronLeft size={15} />
        </button>
        <span className="mono">{tr("ins.from", { t: fmt(ins.srcIn) })}</span>
        <button className="icon-btn sm" title={tr("ins.next")} onClick={() => shiftInsertSource(ins.id, 1)}>
          <ChevronRight size={15} />
        </button>
        <button className="icon-btn sm danger" title={tr("edit.delete")} onClick={() => deleteEdit(ins.id)}>
          <Trash2 size={14} />
        </button>
      </div>
    );
  }
  if (aud) {
    return (
      <div className="edit-bar">
        <span className="nm">{aud.clip ? baseName(aud.clip.filePath) : tr("aud.removed")}</span>
        <span className="mono">
          {fmt(aud.start)} – {fmt(aud.end)}
        </span>
        <button className="btn btn-soft btn-sm" onClick={() => deleteEdit(aud.id)}>
          <Undo2 size={14} />
          {tr("aud.restore")}
        </button>
      </div>
    );
  }
  return <span className="tl-hint">{tr("aud.selectHint")}</span>;
}
