import { useQueryClient } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import { emit, listen, type UnlistenFn } from "@tauri-apps/api/event";
import { appDataDir } from "@tauri-apps/api/path";
import { useCallback } from "react";

import { useMountEffect } from "@/hooks/use-mount-effect";
import { errorMessage } from "@/lib/errors";
import { buildVersionPath, hashPath, pathDelimiter, zipfolderprefix } from "@/lib/helpers";
import { t } from "@/lib/i18n";
import { pickDependencyRelease } from "@/lib/mod-dependencies";
import { modReleaseDownloadUrl } from "@/lib/mod-url";
import { toast } from "@/lib/notify";
import type { ModInfo, OutputMod, PausedDownload, ProgressPayload } from "@/lib/types";
import { claimVersionDownload, releaseVersionDownload } from "@/lib/version-download-lock";
import { useDownloadStore, type DownloadEntry } from "@/stores/downloads";
import { useSettingsStore } from "@/stores/settings";

import { installedModsQueryKey } from "./use-installed-mods";
import { installedVersionsQueryKey } from "./use-installed-versions";
import { modUpdatesQueryKey } from "./use-mod-updates";

const MAX_CONCURRENT = 3;

/**
 * The queue bootstrap (resume-manifest scan) only needs to run once per app
 * session. Every component calling useDownloadManager used to scan the disk on
 * mount - including once per visible download row.
 */
let bootstrapStarted = false;

/** Pauses requested before the Rust command started listening. */
const pauseRequests = new Set<string>();

/** Throttle store updates to once per ~200ms to avoid flooding React renders. */
const lastStoreUpdate = new Map<string, number>();

/** Rolling speed samples per token for ~3s window. */
const speedSamples = new Map<string, { bytes: number; time: number }[]>();

/**
 * Callers that need to continue after a download finishes (importing a
 * profile or modpack waits for its game version) subscribe here instead of
 * polling the store.
 */
type DownloadWaiter = { resolve: () => void; reject: (error: Error) => void };
const completionWaiters = new Map<string, DownloadWaiter[]>();

function settleWaiters(token: string, error?: Error) {
  const waiters = completionWaiters.get(token);
  if (!waiters) return;
  completionWaiters.delete(token);
  for (const waiter of waiters) {
    if (error) waiter.reject(error);
    else waiter.resolve();
  }
}

/**
 * Resolves when the version's download finishes, rejects on failure or
 * cancellation. A missing entry rejects; an already-finished entry resolves.
 */
export function waitForDownload(version: string): Promise<void> {
  const entry = useDownloadStore.getState().entries[version];
  if (!entry) return Promise.reject(new Error("Download is not queued"));
  if (entry.status === "done") return Promise.resolve();
  if (entry.status === "error") {
    return Promise.reject(new Error(entry.error ?? "Download failed"));
  }
  return new Promise((resolve, reject) => {
    const waiters = completionWaiters.get(version) ?? [];
    waiters.push({ resolve, reject });
    completionWaiters.set(version, waiters);
  });
}

function recordSpeedSample(token: string, bytesDownloaded: number) {
  const now = performance.now();
  const samples = speedSamples.get(token) ?? [];
  samples.push({ bytes: bytesDownloaded, time: now });

  // Keep only samples within the last ~3s
  const cutoff = now - 3500;
  while (samples.length > 0 && samples[0].time < cutoff) {
    samples.shift();
  }

  speedSamples.set(token, samples);
}

function computeSpeed(token: string): number | null {
  const samples = speedSamples.get(token);
  if (!samples || samples.length < 2) return null;

  const first = samples[0];
  const last = samples[samples.length - 1];
  const elapsed = (last.time - first.time) / 1000; // seconds
  if (elapsed <= 0) return null;

  const bytesDelta = last.bytes - first.bytes;
  return bytesDelta / elapsed;
}

function eventName(token: string): string {
  // Tauri event names only allow alphanumerics, `-`, `/`, `:` and `_`.
  return `download://${token.replace(/[^\w:/-]/g, "_")}`;
}

/**
 * Refreshes the lists a finished download belongs to. The manager calls this
 * when a download lands unless the queueing caller took the refresh over with
 * `refreshOwnedByCaller`.
 */
export function invalidateQueriesFor(
  entry: Pick<DownloadEntry, "kind" | "modsDirectory">,
  queryClient: ReturnType<typeof useQueryClient>,
): void {
  if (entry.kind === "version") {
    void queryClient.invalidateQueries({ queryKey: installedVersionsQueryKey() });
    return;
  }
  if (entry.modsDirectory) {
    void queryClient.invalidateQueries({
      queryKey: installedModsQueryKey(entry.modsDirectory),
    });
    void queryClient.invalidateQueries({
      queryKey: modUpdatesQueryKey(entry.modsDirectory),
    });
  }
}

async function fetchInstalledModIds(
  queryClient: ReturnType<typeof useQueryClient>,
  modsDirectory: string,
): Promise<Set<string>> {
  const result = await queryClient.fetchQuery({
    queryKey: installedModsQueryKey(modsDirectory),
    queryFn: () => invoke("get_mods", { path: modsDirectory }) as Promise<{ mods: OutputMod[] }>,
    staleTime: 0,
  });
  return new Set((result.mods ?? []).map((mod) => mod.modid.toLowerCase()));
}

export interface DependencyRequest {
  modid: string;
  /** Version requirement from `modinfo.json` (empty when unconstrained). */
  constraint?: string;
}

interface DependencyTarget {
  /** Directory that receives the downloads (`<root>/Mods`). */
  destpath: string;
  /** Profile root whose lists refresh; null for standalone targets. */
  modsDirectory: string | null;
  /** Sheet detail line (destination name). */
  detail: string | null;
}

/**
 * Resolves each dependency through the ModDB API and queues it in the shared
 * downloads sheet. Lookups that fail or have no release are skipped; failed
 * downloads stay visible per entry in the sheet.
 */
async function queueDependencies(
  queryClient: ReturnType<typeof useQueryClient>,
  requests: DependencyRequest[],
  target: DependencyTarget,
): Promise<void> {
  // Independent lookups: run them together instead of one round trip at a
  // time. The queue itself still caps concurrent downloads.
  await Promise.all(requests.map((request) => queueDependency(queryClient, request, target)));
}

/** Resolves one dependency and queues its release, if any. */
async function queueDependency(
  queryClient: ReturnType<typeof useQueryClient>,
  request: DependencyRequest,
  target: DependencyTarget,
): Promise<void> {
  const id = request.modid.trim().toLowerCase();
  if (!id) return;

  try {
    const info = (await invoke("fetch_mod_info", { modid: id })) as ModInfo;
    const release = pickDependencyRelease(info.mod.releases, request.constraint ?? "");
    const url = release ? modReleaseDownloadUrl(release) : null;
    if (!release || !url) return;

    const token = `mod:${info.mod.modid}:${release.modversion}:${hashPath(target.destpath)}`;
    queueModDownload(queryClient, {
      token,
      label: `${info.mod.name} v${release.modversion}`,
      detail: target.detail,
      url,
      destpath: target.destpath,
      modsDirectory: target.modsDirectory,
    });
  } catch {
    // Keep going with the remaining dependencies.
  }
}

/**
 * Reads a finished mod's `modinfo.json` dependencies and queues the missing
 * ones. The queued mods' own dependencies are resolved the same way once their
 * downloads finish.
 *
 * Dependency data only exists inside the mod zip, and the game merely warns
 * about missing dependencies, so this is best effort: failures stay visible as
 * entries in the downloads sheet and never fail the original download.
 */
async function installMissingDependencies(
  queryClient: ReturnType<typeof useQueryClient>,
  entry: DownloadEntry,
): Promise<void> {
  const modsDirectory = entry.modsDirectory;
  const filePath = entry.savedPath;
  if (!modsDirectory || !filePath) return;

  let dependencies: Record<string, string>;
  try {
    dependencies = await invoke<Record<string, string>>("get_mod_dependencies", {
      path: filePath,
    });
  } catch {
    return;
  }

  const installedIds = await fetchInstalledModIds(queryClient, modsDirectory);
  const requests = Object.entries(dependencies)
    .filter(([rawId]) => {
      const id = rawId.trim().toLowerCase();
      return Boolean(id) && id !== "game" && !installedIds.has(id);
    })
    .map(([rawId, constraint]) => ({ modid: rawId.trim(), constraint }));

  await queueDependencies(queryClient, requests, {
    destpath: entry.destpath ?? `${modsDirectory}${pathDelimiter}Mods`,
    modsDirectory,
    detail: entry.detail,
  });
}

/** Starts dependency resolution for a freshly installed mod. */
async function resolveDependencies(
  queryClient: ReturnType<typeof useQueryClient>,
  entry: DownloadEntry,
): Promise<void> {
  if (entry.kind !== "mod" || !entry.modsDirectory) return;
  await installMissingDependencies(queryClient, entry);
}

function queueModDownload(
  queryClient: ReturnType<typeof useQueryClient>,
  request: ModDownloadRequest,
): void {
  const store = useDownloadStore.getState();
  const existing = store.entries[request.token];

  if (existing) {
    // A finished or failed entry from an earlier attempt would make the
    // enqueue a no-op; drop it and start fresh. Anything else is already
    // queued or running and is reused as-is.
    if (existing.status !== "done" && existing.status !== "error") return;
    store.removeEntry(request.token);
  }
  pauseRequests.delete(request.token);
  store.addEntry({
    token: request.token,
    label: request.label,
    detail: request.detail ?? null,
    status: "pending",
    kind: "mod",
    url: request.url,
    destpath: request.destpath,
    modsDirectory: request.modsDirectory ?? null,
    refreshOwnedByCaller: request.refreshOwnedByCaller ?? false,
  });
  processQueue(queryClient);
}

async function doDownload(
  token: string,
  queryClient: ReturnType<typeof useQueryClient>,
): Promise<void> {
  const store = useDownloadStore.getState();
  const entry = store.entries[token];
  if (!entry) return;

  const version = entry.kind === "version" ? token : null;
  store.updateEntry(token, { status: "downloading", speedBps: null });

  let unlisten: UnlistenFn | null = null;
  let claimed = false;

  try {
    // Resolve the request: versions pick the URL and destination themselves,
    // mods carry both in the entry (so retry works without the caller).
    let destpath: string;
    let url: string;
    let extract: boolean;
    let extractdir: string | undefined;
    let zipsubfolderprefix: string | undefined;

    if (version !== null) {
      if (!claimVersionDownload(version)) {
        throw new Error("This version is already downloading");
      }
      claimed = true;

      const appFolder = await appDataDir();
      const { versionsParent, versionsSubdir } = useSettingsStore.getState();
      destpath = buildVersionPath(versionsParent ?? appFolder, version, versionsSubdir);

      const link = (await invoke("get_download_link", { version })) as string;
      if (!link) throw new Error("Download URL not found");
      url = link;
      extract = true;
      extractdir = destpath;
      zipsubfolderprefix = zipfolderprefix();
    } else {
      if (!entry.url || !entry.destpath) throw new Error("Download URL missing");
      destpath = entry.destpath;
      url = entry.url;
      extract = false;
    }

    // Cancelled while resolving the URL: cancel() removed the entry, so don't
    // start a ghost download that nobody can see or stop.
    if (!useDownloadStore.getState().entries[token]) return;

    const evt = eventName(token);

    // Set up progress listener
    unlisten = await listen<ProgressPayload>(evt, (event) => {
      const { phase, downloaded, total, percent, message } = event.payload;

      if (phase === "download") {
        const bytesDownloaded = downloaded ?? 0;
        recordSpeedSample(token, bytesDownloaded);
        const speedBps = computeSpeed(token);

        // Throttle: only push to React store every ~200ms
        const now = performance.now();
        const last = lastStoreUpdate.get(token) ?? 0;
        if (now - last >= 200) {
          lastStoreUpdate.set(token, now);
          store.updateEntry(token, {
            bytesDownloaded,
            totalBytes: total ?? null,
            percent: percent ?? null,
            speedBps,
          });
        }
      } else if (phase === "extract") {
        store.updateEntry(token, { status: "extracting" });
      } else if (phase === "paused") {
        store.updateEntry(token, { status: "paused" });
      } else if (phase === "done") {
        store.updateEntry(token, {
          status: "done",
          percent: 100,
          speedBps: null,
          // Plain downloads report the saved file, which Undo removes later.
          ...(message ? { savedPath: message } : {}),
        });
      }
    });

    // A pause requested during setup never reached Rust; honour it here.
    if (pauseRequests.delete(token)) {
      store.updateEntry(token, { status: "paused" });
      return;
    }

    const result = (await invoke("download_and_maybe_extract", {
      params: {
        destpath,
        emitevent: evt,
        extract,
        extractdir,
        url,
        zipsubfolderprefix,
      },
    })) as string;

    if (result === "paused") {
      store.updateEntry(token, { status: "paused" });
    } else if (result === "cancelled") {
      store.removeEntry(token);
      settleWaiters(token, new Error("Download cancelled"));
    } else if (result === "success") {
      store.updateEntry(token, { status: "done", percent: 100, refreshOwnedByCaller: false });
      settleWaiters(token);
      if (!entry.refreshOwnedByCaller) invalidateQueriesFor(entry, queryClient);
      if (entry.kind === "mod") {
        const finished = useDownloadStore.getState().entries[token];
        if (finished) {
          void resolveDependencies(queryClient, finished).catch(() => {});
        }
      }
    } else if (result === "already_downloaded") {
      store.removeEntry(token);
      settleWaiters(token);
      // The file is on disk: refresh the lists even though nothing downloaded.
      if (!entry.refreshOwnedByCaller) invalidateQueriesFor(entry, queryClient);
    }
  } catch (err: unknown) {
    const message = errorMessage(err);
    store.updateEntry(token, { status: "error", error: message, refreshOwnedByCaller: false });
    settleWaiters(token, new Error(message));
  } finally {
    if (claimed && version !== null) releaseVersionDownload(version);
    pauseRequests.delete(token);
    unlisten?.();
    speedSamples.delete(token);
    lastStoreUpdate.delete(token);
    // Process next in queue
    processQueue(queryClient);
  }
}

function processQueue(queryClient: ReturnType<typeof useQueryClient>): void {
  const store = useDownloadStore.getState();
  const active = Object.values(store.entries).filter(
    (e) => e.status === "downloading" || e.status === "extracting",
  ).length;

  if (active >= MAX_CONCURRENT) return;

  const next = Object.values(store.entries).find((e) => e.status === "pending");
  if (!next) return;

  // Fire and forget — errors handled inside doDownload
  void doDownload(next.token, queryClient);
}

export function useDownloadManager() {
  // `queryClient` is a stable reference from the provider, so it can be used
  // directly; a ref to keep it "current" was only writing during render.
  const queryClient = useQueryClient();

  // On mount: scan for orphaned .resume.json files + process any pending queue.
  // Runs once per session, no matter how many components use this hook.
  useMountEffect(() => {
    if (bootstrapStarted) return;
    bootstrapStarted = true;

    void (async () => {
      const appFolder = await appDataDir();
      const { versionsParent, versionsSubdir } = useSettingsStore.getState();
      const versionRoot = versionsParent ?? appFolder;
      const scanDirs = [versionRoot];
      if (versionsSubdir) {
        scanDirs.push(`${versionRoot}/${versionsSubdir}`);
      }

      const paused = await invoke<PausedDownload[]>("scan_resume_manifests", { dirs: scanDirs });
      const store = useDownloadStore.getState();
      for (const p of paused) {
        if (!store.entries[p.label]) {
          store.addEntry({ token: p.label, label: p.label, status: "paused", kind: "version" });
        }
      }

      processQueue(queryClient);
    })();
  });

  const startDownload = useCallback(
    (version: string) => {
      const store = useDownloadStore.getState();
      const token = version;

      if (store.entries[token]) return;
      pauseRequests.delete(token);

      store.addEntry({ token, label: version, status: "pending", kind: "version" });
      processQueue(queryClient);
    },
    [queryClient],
  );

  const startModDownload = useCallback(
    (request: ModDownloadRequest) => queueModDownload(queryClient, request),
    [queryClient],
  );

  /**
   * Resolves dependencies through the ModDB API and queues them in the
   * downloads sheet (used by the missing-dependencies banner).
   */
  const installDependencies = useCallback(
    (
      requests: DependencyRequest[],
      options: { modsDirectory: string; destpath?: string; detail?: string | null },
    ) =>
      queueDependencies(queryClient, requests, {
        destpath: options.destpath ?? `${options.modsDirectory}${pathDelimiter}Mods`,
        modsDirectory: options.modsDirectory,
        detail: options.detail ?? null,
      }),
    [queryClient],
  );

  const pause = useCallback((version: string) => {
    // Recorded in case the command has not started listening yet.
    pauseRequests.add(version);
    void emit(`${eventName(version)}:pause`);
  }, []);

  const resume = useCallback(
    (version: string) => {
      const store = useDownloadStore.getState();
      const token = version;
      const entry = store.entries[token];

      if (!entry || entry.status !== "paused") return;

      pauseRequests.delete(token);
      store.updateEntry(token, { status: "pending" });
      processQueue(queryClient);
    },
    [queryClient],
  );

  const cancel = useCallback((token: string) => {
    const store = useDownloadStore.getState();
    const entry = store.entries[token];

    pauseRequests.delete(token);
    void emit(`${eventName(token)}:cancel`);

    // Paused downloads have no active task. A paused version cleans up its
    // partial extraction; a cancelled mod drops its partial zip and resume
    // state so a later install starts over instead of silently resuming.
    // Both are awaited: a swallowed failure would leave a partial file behind
    // with no diagnostic.
    const cleanup: Promise<unknown>[] = [];
    if (entry?.status === "paused" && entry.kind === "version") {
      cleanup.push(invoke("remove_installed_version", { version: token }));
    }
    if (entry?.kind === "mod" && entry.destpath && entry.url) {
      cleanup.push(invoke("discard_download", { destpath: entry.destpath, url: entry.url }));
    }

    store.removeEntry(token);
    settleWaiters(token, new Error("Download cancelled"));

    void Promise.all(cleanup).catch((error: unknown) => {
      toast.error(t("downloads.toasts.removeFailed", { label: entry?.label ?? token }), {
        description: errorMessage(error),
      });
    });
  }, []);

  const retry = useCallback(
    (version: string) => {
      const store = useDownloadStore.getState();
      const token = version;
      const entry = store.entries[token];

      if (!entry || entry.status !== "error") return;

      pauseRequests.delete(token);
      store.updateEntry(token, {
        status: "pending",
        error: null,
        bytesDownloaded: 0,
        totalBytes: null,
        percent: null,
        speedBps: null,
      });
      processQueue(queryClient);
    },
    [queryClient],
  );

  /**
   * Reverses a finished download: removes the installed mod file (or the game
   * version) and drops the entry from the sheet.
   */
  const undo = useCallback(
    (token: string) => {
      const store = useDownloadStore.getState();
      const entry = store.entries[token];
      if (!entry || entry.status !== "done") return;

      store.removeEntry(token);

      if (entry.kind === "version") {
        void invoke("remove_installed_version", { version: token })
          .then(() => {
            void queryClient.invalidateQueries({ queryKey: installedVersionsQueryKey() });
          })
          .catch((error: unknown) => {
            toast.error(t("downloads.toasts.removeVersionFailed", { version: token }), {
              description: errorMessage(error),
            });
          });
        return;
      }

      if (!entry.savedPath) {
        toast.error(t("downloads.toasts.downloadNoFile"));
        return;
      }
      // The destination is the profile/server `Mods` folder; removal commands
      // expect the root path that contains it.
      const modsSuffix = `${pathDelimiter}Mods`;
      const modsDirectory =
        entry.modsDirectory ??
        (entry.destpath?.endsWith(modsSuffix)
          ? entry.destpath.slice(0, -modsSuffix.length)
          : entry.destpath) ??
        "";
      void invoke("remove_mod_from_profile", {
        params: { modpath: entry.savedPath, path: modsDirectory },
      })
        .then(() => {
          if (entry.modsDirectory) {
            void queryClient.invalidateQueries({
              queryKey: installedModsQueryKey(entry.modsDirectory),
            });
            void queryClient.invalidateQueries({
              queryKey: modUpdatesQueryKey(entry.modsDirectory),
            });
          }
        })
        .catch((error: unknown) => {
          toast.error(t("downloads.toasts.removeFailed", { label: entry.label }), {
            description: errorMessage(error),
          });
        });
    },
    [queryClient],
  );

  return {
    startDownload,
    startModDownload,
    installDependencies,
    pause,
    resume,
    cancel,
    retry,
    undo,
  };
}

/** A mod (or other file) download queued into the shared sheet. */
export interface ModDownloadRequest {
  token: string;
  label: string;
  detail?: string | null;
  url: string;
  /** Directory that receives the file. */
  destpath: string;
  /** Profile root whose mod lists are refreshed on success. */
  modsDirectory?: string | null;
  /**
   * Set by callers that await `waitForDownload` and refresh the lists in their
   * own mutation (`onSuccess`), so the manager skips its refresh for this
   * attempt. The flag is dropped when the attempt settles, so a retry from the
   * downloads sheet refreshes through the manager.
   */
  refreshOwnedByCaller?: boolean;
}
