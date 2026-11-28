import { useCallback, useEffect, useRef, useState } from "react";

import { useBackend } from "../backend/context";
import type { Backend, BodyInfo, BuildManifest, CheckReport, EngineInfo, HistoryMove, HistoryStatus, NewProjectOptions, ParamValue, Problem, ProjectInfo } from "../backend/types";
import type { Topo } from "../viewer/topo";
import type { ViewerBody } from "../viewer/Viewer";
import { settings } from "../settings";

export type BuildStatus = "idle" | "building" | "built" | "error";

export interface LogEntry {
  time: Date;
  kind: "info" | "error" | "output";
  text: string;
}

export interface ProjectState {
  engine: EngineInfo | null;
  engineError: string | null;
  project: ProjectInfo | null;
  openError: string | null;
  opening: boolean;
  /** True from launch until the last project has been reopened (or there is none to reopen). */
  starting: boolean;
  status: BuildStatus;
  manifest: BuildManifest | null;
  /** Bodies currently shown. A failed build keeps showing the last good model. */
  viewerBodies: ViewerBody[];
  lastBuiltAt: Date | null;
  log: LogEntry[];
  problems: Problem[];
  checking: boolean;
  lastCheck: CheckReport | null;
}

const DEFAULT_COLOR = "#B8BCC4";

/** A body's topology file, or undefined if it can't be read (the body is then shown but not pickable). */
async function loadTopo(backend: Backend, path: string): Promise<Topo | undefined> {
  try {
    return JSON.parse(new TextDecoder().decode(await backend.loadAsset(path))) as Topo;
  } catch {
    return undefined;
  }
}

/**
 * Viewer bodies for a build. A body whose fingerprint and colour match one already shown reuses
 * that object, so its files aren't fetched again and the viewer keeps it as it is.
 */
async function loadViewerBodies(backend: Backend, bodies: BodyInfo[], previous: ViewerBody[]): Promise<ViewerBody[]> {
  const byName = new Map(previous.map((b) => [b.name, b]));
  return Promise.all(
    bodies.map(async (b) => {
      const color = b.color ?? DEFAULT_COLOR;
      const old = byName.get(b.name);
      if (old && b.fingerprint && old.fingerprint === b.fingerprint && old.color === color) return old;
      return {
        name: b.name,
        color,
        fingerprint: b.fingerprint,
        glb: await backend.loadAsset(b.glb!),
        topo: b.topo ? await loadTopo(backend, b.topo) : undefined,
      };
    }),
  );
}

const NO_HISTORY: HistoryStatus = { undo: null, redo: null, back_to_working: false, steps: [], pos: 0, error: null };
const MAX_LOG = 400;
const MAX_RECENT = 8;

function samePath(a: string, b: string) {
  // Windows paths are case-insensitive and may use either separator.
  const norm = (p: string) => p.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  return norm(a) === norm(b);
}

export function useProject() {
  const backend = useBackend();
  const [state, setState] = useState<ProjectState>({
    engine: null,
    engineError: null,
    project: null,
    openError: null,
    opening: false,
    starting: true,
    status: "idle",
    manifest: null,
    viewerBodies: [],
    lastBuiltAt: null,
    log: [],
    problems: [],
    checking: false,
    lastCheck: null,
  });
  const building = useRef(false);
  const pending = useRef(false);
  const projectRef = useRef<ProjectInfo | null>(null);
  const viewerBodiesRef = useRef<ViewerBody[]>([]);
  viewerBodiesRef.current = state.viewerBodies;
  const manifestRef = useRef<BuildManifest | null>(null);
  manifestRef.current = state.manifest;
  /** Bumped on every open/close, so results that belong to a previous project are dropped. */
  const generation = useRef(0);
  const [recent, setRecent] = useState<string[]>(settings.get("recentProjects"));

  const patch = useCallback((p: Partial<ProjectState> | ((s: ProjectState) => Partial<ProjectState>)) => {
    setState((s) => ({ ...s, ...(typeof p === "function" ? p(s) : p) }));
  }, []);

  const log = useCallback(
    (kind: LogEntry["kind"], text: string) => {
      if (!text.trim()) return;
      patch((s) => ({ log: [...s.log, { time: new Date(), kind, text }].slice(-MAX_LOG) }));
    },
    [patch],
  );

  // Start the CAD engine early so the first build doesn't pay Python's startup cost.
  useEffect(() => {
    backend
      .engineInfo()
      .then((engine) => patch({ engine }))
      .catch((e) => patch({ engineError: String(e), starting: false }));
  }, [backend, patch]);

  /**
   * Show the cached build of the files as they are now, if there is one, while the real build runs
   * and replaces it. Undo, redo and setting a value back are then immediate.
   */
  const previewSeq = useRef(0);
  const previewsShown = useRef(0);
  const showCached = useCallback(async () => {
    const gen = generation.current;
    const seq = ++previewSeq.current;
    try {
      const t0 = performance.now();
      const cached = await backend.cachedBuild();
      if (!cached) return;
      const bodies = await loadViewerBodies(backend, cached.bodies.filter((b) => b.glb), viewerBodiesRef.current);
      if (gen !== generation.current || seq !== previewSeq.current || landed.current === seq) return;
      if (!cached.bodies.some((b) => b.glb)) return; // nothing to show: wait for the build, as usual
      previewsShown.current += 1;
      const shown = viewerBodiesRef.current;
      if (bodies.length !== shown.length || bodies.some((b, i) => b !== shown[i])) {
        log("info", `Showing the cached build (${Math.round(performance.now() - t0)} ms) while rebuilding`);
      }
      patch({ manifest: cached, viewerBodies: bodies, problems: cached.problems, lastCheck: null });
    } catch {
      // Only a preview: the real build follows
    }
  }, [backend, log, patch]);
  /** The preview whose real build has already been shown, so a slow preview can't replace it. */
  const landed = useRef(0);

  const rebuild = useCallback(async () => {
    if (!projectRef.current) return;
    if (building.current) {
      pending.current = true; // coalesce edits that arrive mid-build into one more build
      return;
    }
    building.current = true;
    patch({ status: "building" });
    try {
      do {
        pending.current = false;
        const gen = generation.current;
        const previews = previewsShown.current;
        const t0 = performance.now();
        const manifest = await backend.build();
        if (manifest.log) log("output", manifest.log);
        const shown = manifest.bodies.filter((b) => b.glb);
        let viewerBodies: ViewerBody[] | null = null;
        if (shown.length && manifest.exit_code !== 2 && manifest.exit_code !== 3) {
          viewerBodies = await loadViewerBodies(backend, shown, viewerBodiesRef.current);
        }
        if (gen !== generation.current) {
          // The project was switched or closed mid-build: drop this result, build the new one.
          pending.current = projectRef.current !== null;
          continue;
        }
        if (pending.current && previewsShown.current !== previews) {
          continue; // a newer state is already on screen, from the cache: don't flip back to this one
        }
        const ms = Math.round(performance.now() - t0);
        const failed = manifest.exit_code === 2 || manifest.exit_code === 3;
        if (failed) manifest.errors.forEach((e) => log("error", e));
        else log("info", `Built ${manifest.bodies.length} bodies in ${(ms / 1000).toFixed(1)} s`);
        if (!pending.current) landed.current = previewSeq.current;
        patch((s) => ({
          manifest,
          status: failed ? "error" : "built",
          viewerBodies: viewerBodies ?? s.viewerBodies,
          lastBuiltAt: failed ? s.lastBuiltAt : new Date(),
          problems: manifest.problems,
          lastCheck: failed ? s.lastCheck : null, // a new model makes the last full check (and its renders) stale
        }));
      } while (pending.current);
    } catch (e) {
      log("error", String(e));
      patch({ status: "error" });
    } finally {
      building.current = false;
    }
  }, [backend, log, patch]);

  const remember = useCallback((path: string | null, root?: string) => {
    setRecent((r) => {
      const next = root ? [root, ...r.filter((p) => !samePath(p, root))].slice(0, MAX_RECENT) : r.filter((p) => !path || !samePath(p, path));
      settings.set("recentProjects", next);
      return next;
    });
  }, []);

  /** Remove a folder from the recent list (it was moved or deleted). */
  const forgetRecent = useCallback((path: string) => remember(path), [remember]);

  const resetFor = (project: ProjectInfo | null): Partial<ProjectState> => ({
    project,
    viewerBodies: [],
    manifest: null,
    problems: [],
    lastCheck: null,
    lastBuiltAt: null,
    status: "idle",
  });

  /**
   * Show the model from the last session's build (.cad/manifest.json) while the engine starts and
   * rebuilds, so a project opens with something on screen. The fresh build replaces it; bodies
   * that didn't change are kept as they are.
   */
  const showLastBuild = useCallback(
    async (gen: number) => {
      try {
        const last = JSON.parse(new TextDecoder().decode(await backend.loadAsset(".cad/manifest.json"))) as BuildManifest;
        const shown = last.ok ? last.bodies.filter((b) => b.glb) : [];
        if (!shown.length) return;
        const bodies = await loadViewerBodies(backend, shown, []);
        // Too late if the project changed or the fresh build already landed
        if (gen !== generation.current || manifestRef.current || viewerBodiesRef.current.length) return;
        patch((s) => (s.manifest || s.viewerBodies.length ? {} : { viewerBodies: bodies }));
        log("info", "Showing the last build while rebuilding");
      } catch {
        // No earlier build, or its files are gone: wait for the fresh one
      }
    },
    [backend, log, patch],
  );

  /** Open a project folder. Resolves to false (with `openError` set) if it isn't a cadkit project. */
  const openProject = useCallback(
    async (path: string): Promise<boolean> => {
      patch({ opening: true, openError: null });
      try {
        const project = await backend.openProject(path);
        generation.current += 1;
        projectRef.current = project;
        settings.set("lastProject", project.root);
        remember(null, project.root);
        patch({ ...resetFor(project), opening: false });
        log("info", `Opened ${project.root}`);
        void showLastBuild(generation.current);
        void rebuild();
        return true;
      } catch (e) {
        patch({ opening: false, openError: String(e) });
        return false;
      }
    },
    [backend, log, patch, rebuild, remember, showLastBuild],
  );

  const closeProject = useCallback(async () => {
    if (!projectRef.current) return;
    const root = projectRef.current.root;
    generation.current += 1;
    projectRef.current = null;
    settings.set("lastProject", null); // next launch starts on the start screen
    patch({ ...resetFor(null), openError: null });
    try {
      await backend.closeProject();
    } catch (e) {
      log("error", `Closing ${root}: ${String(e)}`);
    }
    log("info", `Closed ${root}`);
  }, [backend, log, patch]);

  /** Create a project from a template and open it. Errors go to the caller (the dialog shows them). */
  const createProject = useCallback(
    async (opts: NewProjectOptions) => {
      const path = await backend.createProject(opts);
      log("info", `Created ${path} from the ${opts.template} template`);
      if (!(await openProject(path))) throw new Error(`Created ${path}, but could not open it`);
    },
    [backend, log, openProject],
  );

  /** Run the checks (full by default: walls, small features, renders). Resolves to the report, or null on failure. */
  const runCheck = useCallback(
    async (level: "fast" | "full" = "full"): Promise<CheckReport | null> => {
      if (!projectRef.current) return null;
      const gen = generation.current;
      patch({ checking: true });
      try {
        const report = await backend.check(level);
        if (gen !== generation.current) return null; // the project changed meanwhile
        if (report.log) log("output", report.log);
        report.errors.forEach((e) => log("error", e));
        report.notes?.forEach((note) => log("info", note));
        const errors = report.problems.filter((p) => p.severity === "error").length;
        const warnings = report.problems.length - errors;
        const parts = [errors && `${errors} error${errors === 1 ? "" : "s"}`, warnings && `${warnings} warning${warnings === 1 ? "" : "s"}`].filter(Boolean);
        log("info", parts.length ? `Check found ${parts.join(" and ")}` : "Check passed: no problems found");
        patch({ lastCheck: report, problems: report.problems, checking: false });
        return report;
      } catch (e) {
        log("error", String(e));
        patch({ checking: false });
        return null;
      }
    },
    [backend, log, patch],
  );

  /** Write one parameter to params.toml. The file watcher then rebuilds, as for any other edit. */
  const setParam = useCallback(
    async (name: string, value: ParamValue) => {
      if (!projectRef.current) return;
      const before = projectRef.current;
      const optimistic = { ...before, params: before.params.map((p) => (p.name === name ? { ...p, value } : p)) };
      projectRef.current = optimistic;
      patch({ project: optimistic });
      try {
        const old = before.params.find((p) => p.name === name)?.value;
        const res = await backend.writeParams({ [name]: value }, old === undefined ? undefined : { [name]: old });
        log("info", `Set ${Object.entries(res.changed).map(([k, v]) => `${k} = ${v}`).join(", ")}`);
        res.warnings.forEach((w) => log("error", w));
      } catch (e) {
        log("error", `Could not set ${name}: ${String(e)}`);
        projectRef.current = before;
        patch({ project: before });
      }
    },
    [backend, log, patch],
  );

  /** Choose the project's printer (project.toml). The watcher then refreshes info and rebuilds. */
  const setPrinter = useCallback(
    async (id: string) => {
      if (!projectRef.current) return;
      const profile = await backend.setProfile(id); // errors go to the caller, which shows them in place
      const [x, y, z] = profile.build_volume_mm;
      log("info", `Printer: ${profile.name} (${x} × ${y} × ${z} mm)`);
      projectRef.current = { ...projectRef.current, profile };
      patch({ project: projectRef.current });
    },
    [backend, log, patch],
  );

  // Rebuild when model files change on disk (the agent or an editor saved something).
  useEffect(() => {
    return backend.onFileChanged(async (paths) => {
      if (!projectRef.current) return;
      log("info", `Changed: ${paths.join(", ")}`);
      if (building.current) pending.current = true; // the build under way is of older files
      void showCached();
      try {
        const project = await backend.projectInfo();
        projectRef.current = project;
        patch({ project });
      } catch {
        /* the build below reports the problem */
      }
      await rebuild();
    });
  }, [backend, log, patch, rebuild, showCached]);

  /** Undo, redo, or back to the last working build. The watcher then refreshes and rebuilds. */
  const historyBusy = useRef(false);
  const historyGo = useCallback(
    async (to: HistoryMove, id?: number) => {
      if (!projectRef.current || historyBusy.current) return; // a held key must not queue up undos
      historyBusy.current = true;
      try {
        const moved = await backend.historyGo(to, id);
        if (!moved) {
          if (to === "jump") return; // already there
          log("info", to === "undo" ? "Nothing to undo" : to === "redo" ? "Nothing to redo" : "No earlier working build");
          return;
        }
        const done = to === "undo" ? "Undid" : to === "redo" ? "Redid" : to === "jump" ? "Went to the state after" : "Went back to the working build after";
        log("info", `${done}: ${moved.label}${moved.files.length ? ` (${moved.files.join(", ")})` : ""}`);
        // Now, rather than when the watcher reports it. The rebuild follows from the watcher.
        if (building.current) pending.current = true;
        if (moved.files.length) void showCached();
        if (moved.skipped.length) log("error", `Too large for undo, left as they are: ${moved.skipped.join(", ")}`);
      } catch {
        /* onHistory reports it */
      } finally {
        historyBusy.current = false;
      }
    },
    [backend, log, showCached],
  );

  // Say once why undo doesn't work (say, too many files), not on every save.
  const historyError = useRef<string | null>(null);
  // Not part of ProjectState: Rust sends a project's history while opening it, before the state is reset for it.
  const [history, setHistory] = useState<HistoryStatus>(NO_HISTORY);
  useEffect(() => {
    return backend.onHistory((status) => {
      const { error } = status;
      setHistory(status);
      if (error && error !== historyError.current) log("error", `Undo history: ${error}`);
      historyError.current = error;
    });
  }, [backend, log]);

  // A terminal `cadkit check` (usually the agent's) ran in our engine: say so in the log.
  useEffect(() => {
    return backend.onAgentRun((run) => {
      const what = `cadkit ${run.op}${run.level === "full" ? " --full" : ""}`;
      if (run.running) {
        log("info", `Agent: running ${what}`);
        return;
      }
      const secs = run.duration_ms != null ? ` in ${(run.duration_ms / 1000).toFixed(1)} s` : "";
      const errors = run.problems?.filter((p) => p.severity === "error").length ?? 0;
      const warnings = (run.problems?.length ?? 0) - errors;
      const outcome =
        run.exit_code === 2 || run.exit_code === 3
          ? "failed"
          : errors || warnings
            ? [errors && `${errors} problem${errors === 1 ? "" : "s"}`, warnings && `${warnings} warning${warnings === 1 ? "" : "s"}`]
                .filter(Boolean)
                .join(" and ")
            : "no problems";
      log("info", `Agent: ${what} finished${secs}: ${outcome}${run.model_reused ? " (reused the last build)" : ""}`);
    });
  }, [backend, log]);

  // On startup: open the project given at launch, else the last one. Without waiting for the
  // engine: the last build shows at once, and the first rebuild waits for the engine itself.
  const reopened = useRef(false);
  useEffect(() => {
    if (reopened.current) return;
    reopened.current = true;
    backend
      .initialProject()
      .catch(() => null)
      .then(async (startup) => {
        const initial = startup?.path ?? null;
        const path = initial ?? (startup?.restore === false ? null : settings.get("lastProject"));
        if (path && !(await openProject(path)) && !initial) {
          settings.set("lastProject", null); // a moved or deleted folder: start on the start screen
          patch({ openError: null });
        }
      })
      .finally(() => patch({ starting: false }));
  }, [backend, openProject, patch]);

  return { state, recent, openProject, closeProject, createProject, forgetRecent, rebuild, runCheck, setParam, setPrinter, history, historyGo, log };
}
