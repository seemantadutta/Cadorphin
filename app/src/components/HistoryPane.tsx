import { useEffect, useRef, useState } from "react";

import type { HistoryMove, HistoryStatus, HistoryStep } from "../backend/types";
import { settings } from "../settings";

interface Props {
  history: HistoryStatus;
  onGo: (to: HistoryMove, id?: number) => void;
  onClose: () => void;
}

const MIN_H = 90;

function when(ms: number): string {
  const d = new Date(ms);
  const time = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return d.toDateString() === new Date().toDateString() ? time : `${d.toLocaleDateString([], { month: "short", day: "numeric" })} ${time}`;
}

function tooltip(s: HistoryStep, undone: boolean): string {
  const lines = [s.label, `${s.by_app ? "Changed in Cadorphin" : "Changed by an agent or editor"}, ${new Date(s.time_ms).toLocaleString()}`];
  if (s.files.length) lines.push(s.files.join(", "));
  if (s.built === false) lines.push("The model didn't build in this state");
  if (undone) lines.push("Undone: the next change you or an agent makes drops it");
  return lines.join("\n");
}

/** The project's changes, newest first. Clicking one, or the arrow keys, puts the model back to just after it. */
export function HistoryPane({ history, onGo, onClose }: Props) {
  const { steps, pos } = history;
  const [height, setHeight] = useState(settings.get("historyHeight"));
  const current = useRef<HTMLLIElement>(null);

  useEffect(() => {
    current.current?.scrollIntoView({ block: "nearest" });
  }, [pos, steps.length]);

  const startResize = (e: React.PointerEvent) => {
    e.preventDefault();
    const startY = e.clientY;
    const pane = (e.currentTarget as HTMLElement).parentElement!;
    const startH = pane.offsetHeight;
    const max = pane.parentElement!.offsetHeight * 0.75;
    let h = startH;
    const move = (ev: PointerEvent) => {
      h = Math.round(Math.min(max, Math.max(MIN_H, startH + (startY - ev.clientY))));
      setHeight(h);
    };
    const up = () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
      settings.set("historyHeight", h);
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    const target =
      e.key === "ArrowUp" ? pos + 1 : e.key === "ArrowDown" ? pos - 1 : e.key === "Home" ? steps.length - 1 : e.key === "End" ? 0 : null;
    if (target === null) return;
    e.preventDefault();
    if (target !== pos && steps[target]) onGo("jump", steps[target].id);
  };

  return (
    <section className="history-pane" style={{ height }} aria-label="History">
      <div className="resize-handle" onPointerDown={startResize} title="Drag to resize" />
      <header className="history-head">
        <span className="history-title">History</span>
        <span className="tree-count">{steps.length}</span>
        <button className="icon-btn" disabled={history.redo === null} onClick={() => onGo("redo")} aria-label="Redo" title={history.redo === null ? "Nothing to redo" : `Redo: ${history.redo}`}>
          ↑
        </button>
        <button className="icon-btn" disabled={history.undo === null} onClick={() => onGo("undo")} aria-label="Undo" title={history.undo === null ? "Nothing to undo" : `Undo: ${history.undo}`}>
          ↓
        </button>
        <button className="icon-btn" onClick={onClose} aria-label="Hide history" title="Hide history (View menu shows it again)">
          ×
        </button>
      </header>
      <ul
        className="history-list"
        role="listbox"
        tabIndex={0}
        aria-label="Changes, newest first"
        aria-activedescendant={steps[pos] ? `history-${steps[pos].id}` : undefined}
        onKeyDown={onKeyDown}
      >
        {!steps.length && <li className="muted small tree-empty">No history</li>}
        {steps
          .map((s, i) => (
            <li
              key={s.id}
              id={`history-${s.id}`}
              ref={i === pos ? current : undefined}
              role="option"
              aria-selected={i === pos}
              className={`history-row${i === pos ? " current" : ""}${i > pos ? " undone" : ""}`}
              title={tooltip(s, i > pos)}
              onClick={() => i !== pos && onGo("jump", s.id)}
            >
              <span className={`history-dot${s.built === false ? " broken" : s.by_app ? " app" : ""}`} aria-hidden="true" />
              <span className="history-label">{s.label}</span>
              {s.built === false && <span className="visually-hidden">did not build</span>}
              <span className="history-time muted">{when(s.time_ms)}</span>
            </li>
          ))
          .reverse()}
      </ul>
    </section>
  );
}
