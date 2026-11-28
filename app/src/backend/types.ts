/**
 * The only way UI code talks to the outside world. Implemented by TauriBackend (desktop) and
 * MockBackend (tests, and running the UI in a plain browser); a WebSocketBackend can be added later
 * for a browser version. Message shapes mirror cadkit's JSON output (docs/cadkit-cli.md).
 */

export type Unsubscribe = () => void;
export type TerminalId = string;

export interface ParamSpec {
  name: string;
  value: number | string | boolean;
  unit?: string;
  min?: number;
  max?: number;
  step?: number;
  label?: string;
  group?: string;
}

/** A printer profile as `cadkit` summarises it (profiles/*.json). */
export interface PrinterProfile {
  id: string;
  name: string;
  /** Groups the printer list, e.g. "Bambu Lab" or "Generic". */
  vendor?: string | null;
  build_volume_mm: [number, number, number];
  plate_mm: [number, number];
}

/** Ids the native menu sends (app/src-tauri/src/lib.rs, build_menu). */
export type MenuId =
  | "new"
  | "open"
  | "close"
  | "export"
  | "undo"
  | "redo"
  | "back_to_working"
  | "toggle_history"
  | "preferences"
  | "about"
  | "check_updates";

/** "jump" goes to the step with a given id. */
export type HistoryMove = "undo" | "redo" | "back_to_working" | "jump";

/** One change in the project's history. */
export interface HistoryStep {
  id: number;
  label: string;
  /** Made in the app, rather than by an agent or editor. */
  by_app: boolean;
  time_ms: number;
  /** Did the model build in this state? null = not built yet. */
  built: boolean | null;
  files: string[];
}

/** What Undo and Redo would change now (null = nothing to undo or redo). */
export interface HistoryStatus {
  undo: string | null;
  redo: string | null;
  back_to_working: boolean;
  /** Oldest first; `pos` is the one the project is at. */
  steps: HistoryStep[];
  pos: number;
  error: string | null;
}

/** Preferences for undo. `cache_mb` is per project; 0 turns the build cache off. */
export interface Limits {
  steps: number;
  cache_mb: number;
}

/** An undo or redo that was done. */
export interface HistoryMoved {
  label: string;
  files: string[];
  /** Files too large for the history, left as they are. */
  skipped: string[];
}

/**
 * A `cadkit build/check/export` from a terminal (usually the agent) that ran in the app's engine.
 * Sent when it starts (`running`) and when it ends.
 */
export interface AgentRun {
  op: "build" | "check" | "export";
  level?: string;
  running: boolean;
  exit_code?: number;
  duration_ms?: number;
  model_reused?: boolean;
  problems?: Problem[];
}

/** A newer Cadorphin release, from the updater. */
export interface AppUpdate {
  version: string;
  notes?: string;
}

/** A project template for `cadkit new` (templates/). */
export interface ProjectTemplate {
  id: string;
  description: string;
}

/** What to open at launch: `path` if given; else the last project, unless `restore` is false. */
export interface StartupProject {
  path: string | null;
  restore: boolean;
}

export interface NewProjectOptions {
  /** Folder the project folder is created in. */
  parent: string;
  /** Name of the new project folder (also the project's name). */
  name: string;
  template: string;
  profile: string;
  /** What the design is for. Added to CLAUDE.md, AGENTS.md and GEMINI.md as a "Design brief". */
  description?: string;
}

/** Output of `cadkit info --json`. */
export interface ProjectInfo {
  root: string;
  name: string;
  units: string;
  profile: PrinterProfile;
  params: ParamSpec[];
  params_error: string | null;
  files: string[];
}

/** First line of `cadkit serve`: versions of the running engine. */
export interface EngineInfo {
  cadkit: string;
  build123d: string;
  python?: string;
  startup_ms?: number;
}

export interface Problem {
  severity: "error" | "warning";
  code: string;
  message: string;
  body?: string;
  bodies?: string[];
  location?: [number, number, number];
}

export interface BodyInfo {
  name: string;
  material: string | null;
  color: string | null;
  bbox: [number, number, number];
  bbox_min: [number, number, number];
  volume_mm3: number;
  valid: boolean;
  glb?: string;
  /** Face and edge descriptions for point-and-fix (cadkit/topology.py). */
  topo?: string;
  /** Hash of the body's exact geometry: unchanged between builds means the same viewer files. */
  fingerprint?: string;
}

/** Output of `cadkit build --json` (also written to .cad/manifest.json). */
export interface BuildManifest {
  ok: boolean;
  exit_code: number;
  duration_ms?: number;
  script_ms?: number;
  bodies: BodyInfo[];
  problems: Problem[];
  errors: string[];
  notes?: string[];
  log?: string;
  timeout?: boolean;
}

/** Output of `cadkit check --json`. */
export interface CheckReport {
  ok: boolean;
  exit_code: number;
  duration_ms?: number;
  script_ms?: number;
  bodies: BodyInfo[];
  problems: Problem[];
  errors: string[];
  notes: string[];
  log?: string;
  /** Full check only: the PNG renders (project-relative) and the limits the walls were checked against. */
  renders?: string[];
  checks?: { min_wall_mm: number; nozzle_mm: number };
}

/** Output of `cadkit export --json`. */
export interface ExportResult {
  ok: boolean;
  exit_code: number;
  files: string[];
  problems: Problem[];
  errors: string[];
  notes: string[];
}

export type ParamValue = number | string | boolean;

/** Output of `cadkit set --json`. */
export interface SetParamsResult {
  changed: Record<string, ParamValue>;
  warnings: string[];
}

export interface Backend {
  /** Starts the CAD engine if needed. Rejects with a setup message if Python/cadkit is missing. */
  engineInfo(): Promise<EngineInfo>;
  /** Project requested at launch (command line or environment), if any. */
  initialProject(): Promise<StartupProject>;
  /** Asks the user for a folder. Resolves to null if they cancel. */
  pickFolder(title: string, defaultPath?: string): Promise<string | null>;
  /** Opens a project folder and watches it. Rejects if the folder is not a cadkit project. */
  openProject(path: string): Promise<ProjectInfo>;
  /** Stops watching the open project. */
  closeProject(): Promise<void>;
  listTemplates(): Promise<ProjectTemplate[]>;
  /** Ids of the Claude Code sessions saved for this folder, newest first (`claude --resume <id>` works for each). */
  claudeSessions(cwd: string): Promise<string[]>;
  /** Creates a project from a template (`cadkit new`) and resolves to its path. Does not open it. */
  createProject(opts: NewProjectOptions): Promise<string>;
  /** Re-reads the open project's info (parameters, files) after a change. */
  projectInfo(): Promise<ProjectInfo>;
  onFileChanged(cb: (paths: string[]) => void): Unsubscribe;
  /** Puts the project's files back (undo/redo). The watcher then triggers a rebuild. Null: nothing to do. */
  historyGo(to: HistoryMove, id?: number): Promise<HistoryMoved | null>;
  /** An earlier build of the project's files as they are now, or null. Its files load through loadAsset(). */
  cachedBuild(): Promise<BuildManifest | null>;
  setLimits(limits: Limits): Promise<void>;
  onHistory(cb: (status: HistoryStatus) => void): Unsubscribe;
  /** Terminal cadkit runs handled by the app's engine. */
  onAgentRun(cb: (run: AgentRun) => void): Unsubscribe;
  build(): Promise<BuildManifest>;
  check(level: "fast" | "full"): Promise<CheckReport>;
  /** `force` exports even when the checks find errors. `bodies` limits the export to those bodies (default: all). */
  export(format: "step" | "stl" | "3mf", outDir?: string, force?: boolean, bodies?: string[]): Promise<ExportResult>;
  /** Opens a folder (absolute, or relative to the project) in the system file manager. */
  revealFolder(path: string): Promise<void>;
  readFile(path: string): Promise<string>;
  /**
   * Point-and-fix: writes .cad/selection.json (and the highlighted screenshot as .cad/selection.png)
   * for the agent. `null` means the selection was cleared: both files are removed.
   */
  writeSelection(json: string | null, png?: Uint8Array): Promise<void>;
  /** Changes values in params.toml (via `cadkit set`). The watcher then triggers a rebuild. */
  writeParams(values: Record<string, ParamValue>, previous?: Record<string, ParamValue>): Promise<SetParamsResult>;
  /** Bundled printer profiles plus the open project's own `profiles/` folder. */
  listProfiles(): Promise<PrinterProfile[]>;
  /** Sets the open project's printer (`profile` in project.toml). The watcher then refreshes and rebuilds. */
  setProfile(id: string): Promise<PrinterProfile>;
  /** Native menu clicks. Backends without a native menu never call `cb`. */
  onMenu(cb: (id: MenuId) => void): Unsubscribe;
  /** Cadorphin's own version. */
  appVersion(): Promise<string>;
  /** Looks for a newer release. Null when up to date, and always in builds that can't update themselves (dev, preview). */
  checkForUpdate(): Promise<AppUpdate | null>;
  /**
   * Downloads and installs the update the last checkForUpdate found, then restarts Cadorphin.
   * `onProgress` gets the fraction downloaded, or null when the size is unknown.
   */
  installUpdate(onProgress?: (fraction: number | null) => void): Promise<void>;
  /**
   * Opens the user's shell in a PTY (default cwd: the project folder). `command`, if given, is typed
   * into the shell after it starts; the shell stays open when the command exits.
   */
  openTerminal(opts: { cwd?: string; command?: string; cols: number; rows: number }): Promise<TerminalId>;
  writeTerminal(id: TerminalId, data: string): void;
  resizeTerminal(id: TerminalId, cols: number, rows: number): void;
  /** Output may arrive before the subscription; it is buffered and replayed. */
  onTerminalData(id: TerminalId, cb: (data: string) => void): Unsubscribe;
  onTerminalExit(id: TerminalId, cb: (code: number | null) => void): Unsubscribe;
  closeTerminal(id: TerminalId): Promise<void>;
  /** GLB files and renders, as raw bytes. Paths are relative to the project folder. */
  loadAsset(path: string): Promise<ArrayBuffer>;
}
