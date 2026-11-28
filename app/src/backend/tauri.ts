import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { relaunch } from "@tauri-apps/plugin-process";
import { check, type Update } from "@tauri-apps/plugin-updater";

import type {
  AgentRun,
  AppUpdate,
  Backend,
  BuildManifest,
  CheckReport,
  EngineInfo,
  ExportResult,
  HistoryMove,
  HistoryMoved,
  HistoryStatus,
  Limits,
  MenuId,
  NewProjectOptions,
  ParamValue,
  PrinterProfile,
  ProjectTemplate,
  ProjectInfo,
  SetParamsResult,
  StartupProject,
  TerminalId,
  Unsubscribe,
} from "./types";
import { settings } from "../settings";

/**
 * Routes one app-wide Tauri event to per-terminal subscribers. Events for a terminal that has no
 * subscriber yet (output that arrives before openTerminal() resolves) are buffered and replayed.
 */
class TerminalEvents<T> {
  private subs = new Map<TerminalId, (payload: T) => void>();
  private pending = new Map<TerminalId, T[]>();

  constructor(event: string, pick: (raw: { id: string } & Record<string, unknown>) => T) {
    void listen<{ id: string } & Record<string, unknown>>(event, (e) => {
      const value = pick(e.payload);
      const cb = this.subs.get(e.payload.id);
      if (cb) cb(value);
      else this.pending.set(e.payload.id, [...(this.pending.get(e.payload.id) ?? []), value]);
    });
  }

  subscribe(id: TerminalId, cb: (payload: T) => void): Unsubscribe {
    this.subs.set(id, cb);
    this.pending.get(id)?.forEach(cb);
    this.pending.delete(id);
    return () => {
      if (this.subs.get(id) === cb) this.subs.delete(id);
    };
  }
}

/** listen() resolves asynchronously; this returns a synchronous unsubscribe that is safe to call early. */
function subscribe<T>(event: string, cb: (payload: T) => void): Unsubscribe {
  let stop: (() => void) | null = null;
  let cancelled = false;
  void listen<T>(event, (e) => cb(e.payload)).then((un) => {
    if (cancelled) un();
    else stop = un;
  });
  return () => {
    cancelled = true;
    stop?.();
  };
}

/** Desktop backend: Tauri commands implemented in app/src-tauri/src/lib.rs. */
export class TauriBackend implements Backend {
  private termData = new TerminalEvents<string>("terminal-data", (p) => p.data as string);
  private termExit = new TerminalEvents<number | null>("terminal-exit", (p) => (p.code as number | null) ?? null);

  engineInfo() {
    return invoke<EngineInfo>("engine_info");
  }

  initialProject() {
    return invoke<StartupProject>("initial_project");
  }

  async pickFolder(title: string, defaultPath?: string) {
    const picked = await open({ directory: true, multiple: false, title, defaultPath });
    return typeof picked === "string" ? picked : null;
  }

  closeProject() {
    return invoke<void>("close_project");
  }

  claudeSessions(cwd: string) {
    return invoke<string[]>("claude_sessions", { cwd });
  }

  listTemplates() {
    return invoke<ProjectTemplate[]>("list_templates");
  }

  createProject(opts: NewProjectOptions) {
    return invoke<string>("create_project", { ...opts, description: opts.description?.trim() || null });
  }

  openProject(path: string) {
    const limits: Limits = { steps: settings.get("undoSteps"), cache_mb: settings.get("buildCacheMb") };
    return invoke<ProjectInfo>("open_project", { path, limits });
  }

  projectInfo() {
    return invoke<ProjectInfo>("project_info");
  }

  onFileChanged(cb: (paths: string[]) => void): Unsubscribe {
    return subscribe<string[]>("files-changed", cb);
  }

  historyGo(to: HistoryMove, id?: number) {
    return invoke<HistoryMoved | null>("history_go", { to, id });
  }

  cachedBuild() {
    return invoke<BuildManifest | null>("cached_build");
  }

  setLimits(limits: Limits) {
    return invoke<void>("set_limits", { limits });
  }

  onHistory(cb: (status: HistoryStatus) => void): Unsubscribe {
    return subscribe<HistoryStatus>("history-changed", cb);
  }

  onAgentRun(cb: (run: AgentRun) => void): Unsubscribe {
    return subscribe<AgentRun>("agent-run", cb);
  }

  onMenu(cb: (id: MenuId) => void): Unsubscribe {
    return subscribe<MenuId>("menu", cb);
  }

  appVersion() {
    return getVersion();
  }

  private update: Update | null = null;

  async checkForUpdate(): Promise<AppUpdate | null> {
    if (import.meta.env.DEV) return null; // a dev build must not replace itself with a release
    this.update = await check();
    return this.update ? { version: this.update.version, notes: this.update.body || undefined } : null;
  }

  async installUpdate(onProgress?: (fraction: number | null) => void) {
    const update = this.update;
    if (!update) throw new Error("No update to install. Check for updates first.");
    let total = 0;
    let done = 0;
    await update.downloadAndInstall((e) => {
      if (e.event === "Started") {
        total = e.data.contentLength ?? 0;
        onProgress?.(total ? 0 : null);
      } else if (e.event === "Progress") {
        done += e.data.chunkLength;
        onProgress?.(total ? Math.min(done / total, 1) : null);
      }
    });
    await relaunch(); // Windows never gets here: the installer closes the app itself
  }

  listProfiles() {
    return invoke<PrinterProfile[]>("list_profiles");
  }

  setProfile(id: string) {
    return invoke<PrinterProfile>("set_profile", { profile: id });
  }

  build() {
    return invoke<BuildManifest>("build");
  }

  check(level: "fast" | "full") {
    return invoke<CheckReport>("check", { level });
  }

  export(format: "step" | "stl" | "3mf", outDir?: string, force?: boolean, bodies?: string[]) {
    return invoke<ExportResult>("export", { format, outDir: outDir ?? null, force: force ?? false, bodies: bodies ?? null });
  }

  async revealFolder(path: string) {
    await invoke("reveal_folder", { path });
  }

  readFile(path: string) {
    return invoke<string>("read_file", { path });
  }

  loadAsset(path: string) {
    return invoke<ArrayBuffer>("load_asset", { path });
  }

  async writeSelection(json: string | null, png?: Uint8Array) {
    await invoke("write_selection", { json, png: png ? Array.from(png) : null });
  }

  writeParams(values: Record<string, ParamValue>, previous?: Record<string, ParamValue>) {
    return invoke<SetParamsResult>("write_params", { values, previous });
  }

  openTerminal(opts: { cwd?: string; command?: string; cols: number; rows: number }) {
    return invoke<TerminalId>("open_terminal", { cwd: opts.cwd ?? null, command: opts.command ?? null, cols: opts.cols, rows: opts.rows });
  }

  writeTerminal(id: TerminalId, data: string) {
    void invoke("write_terminal", { id, data }).catch(() => {});
  }

  resizeTerminal(id: TerminalId, cols: number, rows: number) {
    void invoke("resize_terminal", { id, cols, rows }).catch(() => {});
  }

  onTerminalData(id: TerminalId, cb: (data: string) => void) {
    return this.termData.subscribe(id, cb);
  }

  onTerminalExit(id: TerminalId, cb: (code: number | null) => void) {
    return this.termExit.subscribe(id, cb);
  }

  async closeTerminal(id: TerminalId) {
    await invoke("close_terminal", { id });
  }
}
