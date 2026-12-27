import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  AlertCircle,
  ArrowDownToLine,
  Download,
  FileText,
  RefreshCw,
  RotateCcw,
  Search,
  Settings,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AppCard } from "./components/AppCard";
import { LogViewerModal } from "./components/LogViewerModal";
import {
  ProcessConfirmDialog,
  type ProcessActionKind,
} from "./components/ProcessConfirmDialog";
import { SettingsModal } from "./components/SettingsModal";
import { ToastStack } from "./components/ToastStack";
import type {
  AppSettings,
  AppStatusDto,
  AppTaskState,
  ExportedLogFileDto,
  FilterTab,
  InstallFailurePayload,
  InstallProgressEvent,
  OpenFolderErrorCode,
  OpenFolderFailurePayload,
  ReleaseNotesDto,
  ReleaseNotesState,
  SelfUpdateCheckDto,
  SelfUpdateProgressEvent,
  SelfUpdateTaskState,
  ToastItem,
  ToastVariant,
  TranslationState,
} from "./types/app";

const GOOGLE_TRANSLATE_URL_LIMIT = 1800;

function legacyCopyText(text: string): boolean {
  const previousFocus = document.activeElement as HTMLElement | null;
  const field = document.createElement("textarea");
  field.value = text;
  field.setAttribute("readonly", "");
  field.style.cssText =
    "position:fixed;inset-block-start:0;inset-inline-start:0;opacity:0;pointer-events:none;";
  document.body.append(field);
  field.select();
  try {
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    field.remove();
    previousFocus?.focus({ preventScroll: true });
  }
}

function buildNotesVersionKey(app: AppStatusDto): string {
  return `${app.latest_tag ?? ""}::${app.latest_version ?? ""}`;
}

interface QueuedInstallTask {
  appId: string;
  targetTag: string | null;
  queuedByBatch: boolean;
}

function extractInstallFailure(err: unknown): InstallFailurePayload {
  if (typeof err === "string") {
    return {
      message: err,
      fallback_tag: null,
      fallback_version: null,
      cancelled: false,
      cancel_reason: null,
    };
  }
  if (err && typeof err === "object") {
    const candidate = err as Partial<InstallFailurePayload>;
    if (typeof candidate.message === "string" && candidate.message.trim().length > 0) {
      const cancelReason =
        candidate.cancel_reason === "download_cancelled" ||
        candidate.cancel_reason === "install_cancelled"
          ? candidate.cancel_reason
          : null;
      return {
        message: candidate.message,
        fallback_tag:
          typeof candidate.fallback_tag === "string" ? candidate.fallback_tag : null,
        fallback_version:
          typeof candidate.fallback_version === "string"
            ? candidate.fallback_version
            : null,
        cancelled: Boolean(candidate.cancelled),
        cancel_reason: cancelReason,
      };
    }
  }
  return {
    message: "Не удалось установить обновление программы",
    fallback_tag: null,
    fallback_version: null,
    cancelled: false,
    cancel_reason: null,
  };
}

function extractOpenFolderFailure(err: unknown): OpenFolderFailurePayload {
  if (typeof err === "string" && err.trim().length > 0) {
    return {
      code: "launch_failed",
      message: err,
    };
  }
  if (err && typeof err === "object") {
    const candidate = err as Partial<OpenFolderFailurePayload>;
    if (typeof candidate.message === "string" && candidate.message.trim().length > 0) {
      const code: OpenFolderErrorCode =
        candidate.code === "file_missing" ||
        candidate.code === "invalid_path" ||
        candidate.code === "launch_failed"
          ? candidate.code
          : "launch_failed";
      return {
        code,
        message: candidate.message,
      };
    }
  }
  return {
    code: "launch_failed",
    message: "Не удалось открыть папку с загруженным файлом",
  };
}

const DEFAULT_APP_SETTINGS: AppSettings = {
  auto_check_updates: true,
  close_behavior: "exit",
  tray_completion_behavior: "notify_only",
};

interface PendingProcessPrompt {
  app: AppStatusDto;
  runningProcesses: string[];
  actionKind: ProcessActionKind;
  resolve: (confirmed: boolean) => void;
}

const FILTER_TABS: { id: FilterTab; label: string }[] = [
  { id: "all", label: "Все" },
  { id: "installed", label: "Установленные" },
  { id: "updates", label: "Доступны обновления" },
];

const INITIAL_SCAN_TIMEOUT_MS = 15000;

function invokeWithTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  timeoutMessage: string
): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = window.setTimeout(() => {
      reject(new Error(timeoutMessage));
    }, timeoutMs);

    promise.then(
      (value) => {
        window.clearTimeout(timer);
        resolve(value);
      },
      (err) => {
        window.clearTimeout(timer);
        reject(err);
      }
    );
  });
}

function formatSummary(
  apps: AppStatusDto[],
  hasChecked: boolean,
  isQueueRunning: boolean,
  hasError: boolean
): string {
  if (isQueueRunning) {
    return "Выполняется операция с программами…";
  }
  if (apps.length === 0) {
    return hasError ? "Ошибка сканирования реестра" : "Нет отслеживаемых программ";
  }

  const installedCount = apps.filter((a) => a.is_installed).length;
  if (!hasChecked) {
    return `Программ в каталоге: ${apps.length} · Установлено: ${installedCount}`;
  }

  const updatesCount = apps.filter((a) => a.status === "update_available").length;
  if (updatesCount > 0) {
    return `Доступно обновлений: ${updatesCount}`;
  }

  const errorsCount = apps.filter((a) => a.status === "error").length;
  if (errorsCount > 0) {
    return `Проверка завершена с ошибками: ${errorsCount}`;
  }

  return "Все установленные программы актуальны";
}

export function App() {
  const [apps, setApps] = useState<AppStatusDto[]>([]);
  const [isInitialLoading, setIsInitialLoading] = useState(true);
  const [isChecking, setIsChecking] = useState(false);
  const [hasChecked, setHasChecked] = useState(false);
  const [globalError, setGlobalError] = useState<string | null>(null);

  const [activeTab, setActiveTab] = useState<FilterTab>("all");
  const [searchQuery, setSearchQuery] = useState("");

  const [taskStates, setTaskStates] = useState<Record<string, AppTaskState>>({});
  const [cancellingIds, setCancellingIds] = useState<Record<string, boolean>>({});
  const [isQueueRunning, setIsQueueRunning] = useState(false);
  const [pendingPrompt, setPendingPrompt] = useState<PendingProcessPrompt | null>(null);
  const [isClosingProcess, setIsClosingProcess] = useState(false);
  const [processCloseError, setProcessCloseError] = useState<string | null>(null);
  const [toasts, setToasts] = useState<ToastItem[]>([]);

  const [appVersion, setAppVersion] = useState("1.5.1");
  const [settings, setSettings] = useState<AppSettings>(DEFAULT_APP_SETTINGS);
  const [isSettingsOpen, setIsSettingsOpen] = useState(false);
  const [isSavingSettings, setIsSavingSettings] = useState(false);
  const [settingsError, setSettingsError] = useState<string | null>(null);
  const [selfUpdateInfo, setSelfUpdateInfo] = useState<SelfUpdateCheckDto | null>(null);
  const [isCheckingSelfUpdate, setIsCheckingSelfUpdate] = useState(false);
  const [selfUpdateError, setSelfUpdateError] = useState<string | null>(null);
  const [selfUpdateTask, setSelfUpdateTask] = useState<SelfUpdateTaskState | null>(null);
  const [isCancellingSelfUpdate, setIsCancellingSelfUpdate] = useState(false);

  const [isLogModalOpen, setIsLogModalOpen] = useState(false);
  const [logContent, setLogContent] = useState("");
  const [isLogLoading, setIsLogLoading] = useState(false);
  const [logLoadError, setLogLoadError] = useState<string | null>(null);
  const [logContextError, setLogContextError] = useState<string | null>(null);
  const [isExportingLog, setIsExportingLog] = useState(false);
  const [logExportError, setLogExportError] = useState<string | null>(null);
  const [expandedNotesById, setExpandedNotesById] = useState<Record<string, boolean>>({});
  const [releaseNotesById, setReleaseNotesById] = useState<Record<string, ReleaseNotesState>>({});
  const [translationsById, setTranslationsById] = useState<Record<string, TranslationState>>({});

  const queueRef = useRef<QueuedInstallTask[]>([]);
  const currentTaskRef = useRef<QueuedInstallTask | null>(null);
  const queueBusyRef = useRef(false);
  const isBatchUpdateAllRef = useRef(false);
  const batchStopRequestedRef = useRef(false);
  const appsRef = useRef<AppStatusDto[]>([]);
  const settingsRef = useRef<AppSettings>(DEFAULT_APP_SETTINGS);
  const settingsDirtyRef = useRef(false);
  const tabRefs = useRef<(HTMLButtonElement | null)[]>([]);
  const scanRequestIdRef = useRef(0);
  const toastCounterRef = useRef(0);
  const activeToastIdsRef = useRef<number[]>([]);
  const toastTimersRef = useRef<Map<number, number[]>>(new Map());
  const exportingLogRef = useRef(false);
  const logRequestIdRef = useRef(0);
  const isLogModalOpenRef = useRef(false);
  const releaseNotesRef = useRef<Record<string, ReleaseNotesState>>({});
  const expandedNotesRef = useRef<Record<string, boolean>>({});
  const notesRequestSeqRef = useRef<Record<string, number>>({});
  const translationsRef = useRef<Record<string, TranslationState>>({});
  const translationRequestSeqRef = useRef<Record<string, number>>({});
  const translationInFlightRef = useRef<Set<string>>(new Set());
  const selfUpdateCheckBusyRef = useRef(false);
  const selfUpdateBusyRef = useRef(false);

  useEffect(() => {
    isLogModalOpenRef.current = isLogModalOpen;
  }, [isLogModalOpen]);

  useEffect(() => {
    releaseNotesRef.current = releaseNotesById;
  }, [releaseNotesById]);

  useEffect(() => {
    expandedNotesRef.current = expandedNotesById;
  }, [expandedNotesById]);

  useEffect(() => {
    translationsRef.current = translationsById;
  }, [translationsById]);

  useEffect(() => {
    appsRef.current = apps;
  }, [apps]);

  useEffect(() => {
    settingsRef.current = settings;
  }, [settings]);

  useEffect(() => {
    selfUpdateBusyRef.current =
      selfUpdateTask?.stage === "downloading" || selfUpdateTask?.stage === "launching";
  }, [selfUpdateTask]);

  useEffect(() => {
    const timersMap = toastTimersRef.current;
    return () => {
      for (const timers of timersMap.values()) {
        for (const timerId of timers) {
          window.clearTimeout(timerId);
        }
      }
      timersMap.clear();
    };
  }, []);

  const clearToastTimers = useCallback((id: number) => {
    const timers = toastTimersRef.current.get(id);
    if (timers) {
      for (const timerId of timers) {
        window.clearTimeout(timerId);
      }
      toastTimersRef.current.delete(id);
    }
  }, []);

  const dismissToast = useCallback(
    (id: number) => {
      clearToastTimers(id);
      activeToastIdsRef.current = activeToastIdsRef.current.filter(
        (itemId) => itemId !== id
      );
      setToasts((prev) => prev.filter((item) => item.id !== id));
    },
    [clearToastTimers]
  );

  const pushToast = useCallback(
    (message: string, variant: ToastVariant = "success") => {
      const id = ++toastCounterRef.current;
      const nextIds = [...activeToastIdsRef.current, id];
      const evictedIds =
        nextIds.length > 4 ? nextIds.slice(0, nextIds.length - 4) : [];
      activeToastIdsRef.current = nextIds.slice(-4);
      for (const evictedId of evictedIds) {
        clearToastTimers(evictedId);
      }

      setToasts((prev) =>
        [...prev, { id, message, variant, isClosing: false }].slice(-4)
      );

      const fadeTimer = window.setTimeout(() => {
        setToasts((prev) =>
          prev.map((item) => (item.id === id ? { ...item, isClosing: true } : item))
        );
      }, 4100);

      const removeTimer = window.setTimeout(() => {
        clearToastTimers(id);
        activeToastIdsRef.current = activeToastIdsRef.current.filter(
          (itemId) => itemId !== id
        );
        setToasts((prev) => prev.filter((item) => item.id !== id));
      }, 4500);

      toastTimersRef.current.set(id, [fadeTimer, removeTimer]);
    },
    [clearToastTimers]
  );

  const runSelfUpdateCheck = useCallback(async (silentOnError: boolean) => {
    if (selfUpdateCheckBusyRef.current || selfUpdateBusyRef.current) {
      return;
    }
    selfUpdateCheckBusyRef.current = true;
    setIsCheckingSelfUpdate(true);
    if (!silentOnError) {
      setSelfUpdateError(null);
      setSelfUpdateTask((prev) => (prev?.stage === "failed" ? null : prev));
    }
    try {
      const info = await invoke<SelfUpdateCheckDto>("check_self_update");
      setSelfUpdateInfo(info);
      setSelfUpdateError(null);
      setSelfUpdateTask((prev) => (prev?.stage === "failed" ? null : prev));
    } catch (err) {
      if (!silentOnError) {
        const msg =
          typeof err === "string"
            ? err
            : "Не удалось проверить обновления «Обновщика»";
        setSelfUpdateError(msg);
      }
    } finally {
      selfUpdateCheckBusyRef.current = false;
      setIsCheckingSelfUpdate(false);
    }
  }, []);

  const loadLocalStatus = useCallback(async () => {
    const requestId = ++scanRequestIdRef.current;
    setIsInitialLoading(true);
    setGlobalError(null);
    try {
      const data = await invokeWithTimeout(
        invoke<AppStatusDto[]>("get_apps_status"),
        INITIAL_SCAN_TIMEOUT_MS,
        "Превышено время ожидания ответа от бэкенда (15 сек). Проверьте лог в %LOCALAPPDATA%\\Obnovshik\\obnovshik.log."
      );
      if (requestId === scanRequestIdRef.current) {
        setApps(data);
      }
    } catch (err) {
      if (requestId === scanRequestIdRef.current) {
        const message =
          typeof err === "string"
            ? err
            : err instanceof Error && err.message
              ? err.message
              : "Не удалось прочитать список программ и реестр Windows";
        setGlobalError(message);
      }
    } finally {
      if (requestId === scanRequestIdRef.current) {
        setIsInitialLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    void loadLocalStatus();
  }, [loadLocalStatus]);

  useEffect(() => {
    let active = true;

    void getVersion()
      .then((ver) => {
        if (active && ver) {
          setAppVersion(ver);
        }
      })
      .catch(() => {});

    void invoke<AppSettings>("get_app_settings")
      .then((loaded) => {
        if (!active) {
          return;
        }
        if (!settingsDirtyRef.current) {
          setSettings(loaded);
        }
        const shouldAutoCheck = settingsDirtyRef.current
          ? settingsRef.current.auto_check_updates
          : loaded.auto_check_updates;
        if (shouldAutoCheck) {
          void runSelfUpdateCheck(true);
        }
      })
      .catch(() => {});

    return () => {
      active = false;
    };
  }, [runSelfUpdateCheck]);

  useEffect(() => {
    let disposed = false;
    let unlistenInstall: (() => void) | undefined;
    let unlistenSelfUpdate: (() => void) | undefined;

    void listen<InstallProgressEvent>("install-progress", (event) => {
      const payload = event.payload;
      if (
        payload.stage === "completed" ||
        payload.stage === "cancelled" ||
        payload.stage === "failed" ||
        payload.stage === "installing"
      ) {
        setCancellingIds((prev) => {
          if (!prev[payload.app_id]) {
            return prev;
          }
          const next = { ...prev };
          delete next[payload.app_id];
          return next;
        });
      }

      setTaskStates((prev) => {
        if (payload.stage === "completed" || payload.stage === "cancelled") {
          const next = { ...prev };
          delete next[payload.app_id];
          return next;
        }
        return {
          ...prev,
          [payload.app_id]: {
            stage: payload.stage,
            downloadedBytes: payload.downloaded_bytes,
            totalBytes: payload.total_bytes,
            percent: payload.percent,
            statusMessage: payload.stage === "failed" ? null : payload.message,
            errorMessage: payload.stage === "failed" ? payload.message : null,
            fallbackTag:
              payload.stage === "failed" ? (payload.fallback_tag ?? null) : null,
            fallbackVersion:
              payload.stage === "failed" ? (payload.fallback_version ?? null) : null,
          },
        };
      });
    }).then((fn) => {
      if (disposed) {
        fn();
      } else {
        unlistenInstall = fn;
      }
    });

    void listen<SelfUpdateProgressEvent>("self-update-progress", (event) => {
      const payload = event.payload;
      if (payload.stage === "cancelled") {
        selfUpdateBusyRef.current = false;
        setIsCancellingSelfUpdate(false);
        setSelfUpdateTask(null);
        pushToast("Скачивание обновления Обновщика отменено", "neutral");
        return;
      }
      if (payload.stage === "failed") {
        selfUpdateBusyRef.current = false;
        setIsCancellingSelfUpdate(false);
      } else if (payload.stage === "launching") {
        setIsCancellingSelfUpdate(false);
      }
      setSelfUpdateTask({
        stage: payload.stage,
        downloadedBytes: payload.downloaded_bytes,
        totalBytes: payload.total_bytes,
        percent: payload.percent,
        message: payload.message,
      });
    }).then((fn) => {
      if (disposed) {
        fn();
      } else {
        unlistenSelfUpdate = fn;
      }
    });

    return () => {
      disposed = true;
      if (unlistenInstall) {
        unlistenInstall();
        unlistenInstall = undefined;
      }
      if (unlistenSelfUpdate) {
        unlistenSelfUpdate();
        unlistenSelfUpdate = undefined;
      }
    };
  }, [pushToast]);

  const askUserToCloseProcess = useCallback(
    (
      app: AppStatusDto,
      runningProcesses: string[],
      actionKind: ProcessActionKind
    ): Promise<boolean> => {
      setProcessCloseError(null);
      setIsClosingProcess(false);
      return new Promise((resolve) => {
        setPendingPrompt({ app, runningProcesses, actionKind, resolve });
      });
    },
    []
  );

  const clearQueuedTasks = useCallback(
    (excludeAppId?: string, onlyBatch = false): boolean => {
      const removedIds = new Set<string>();
      const remaining: QueuedInstallTask[] = [];
      for (const entry of queueRef.current) {
        if (entry.appId !== excludeAppId && (!onlyBatch || entry.queuedByBatch)) {
          removedIds.add(entry.appId);
        } else {
          remaining.push(entry);
        }
      }
      queueRef.current = remaining;
      if (removedIds.size === 0) {
        return false;
      }
      setTaskStates((prev) => {
        let changed = false;
        const next = { ...prev };
        for (const id of removedIds) {
          if (next[id]?.stage === "queued") {
            delete next[id];
            changed = true;
          }
        }
        return changed ? next : prev;
      });
      return true;
    },
    []
  );

  const runQueue = useCallback(async () => {
    if (queueBusyRef.current) {
      return;
    }

    queueBusyRef.current = true;
    batchStopRequestedRef.current = false;
    setIsQueueRunning(true);
    try {
      await invoke("begin_task_batch");
    } catch {
      // Не блокируем очередь, если сигнал трею не прошёл.
    }

    try {
      while (queueRef.current.length > 0) {
        if (batchStopRequestedRef.current) {
          const cleared = clearQueuedTasks(undefined, true);
          batchStopRequestedRef.current = false;
          isBatchUpdateAllRef.current = false;
          if (cleared) {
            pushToast("Очередь обновлений остановлена", "neutral");
          }
          if (queueRef.current.length === 0) {
            break;
          }
        }

        const queuedTask = queueRef.current.shift();
        if (!queuedTask) {
          continue;
        }

        const { appId, targetTag, queuedByBatch } = queuedTask;
        const currentApp = appsRef.current.find((item) => item.id === appId);
        if (!currentApp) {
          continue;
        }

        const wasNotInstalled = !currentApp.is_installed;
        currentTaskRef.current = queuedTask;

        try {
          const runningProcesses = await invoke<string[]>("check_process_running", {
            appId,
          });
          if (runningProcesses.length > 0) {
            const actionKind: ProcessActionKind = wasNotInstalled ? "install" : "update";
            const confirmed = await askUserToCloseProcess(
              currentApp,
              runningProcesses,
              actionKind
            );
            if (!confirmed) {
              setTaskStates((prev) => {
                const next = { ...prev };
                delete next[appId];
                return next;
              });
              continue;
            }
          }

          if (batchStopRequestedRef.current && queuedByBatch) {
            setTaskStates((prev) => {
              const next = { ...prev };
              delete next[appId];
              return next;
            });
            clearQueuedTasks(undefined, true);
            batchStopRequestedRef.current = false;
            isBatchUpdateAllRef.current = false;
            if (queueRef.current.length === 0) {
              break;
            }
            continue;
          }

          const updatedApp = await invoke<AppStatusDto>("install_or_update_app", {
            appId,
            knownTag: targetTag ? null : currentApp.latest_tag,
            targetTag,
          });

          setApps((prev) =>
            prev.map((item) => (item.id === updatedApp.id ? updatedApp : item))
          );
          setExpandedNotesById((prev) => {
            if (!prev[updatedApp.id]) {
              return prev;
            }
            const next = { ...prev };
            delete next[updatedApp.id];
            return next;
          });

          const rawVersionLabel =
            updatedApp.installed_version ?? updatedApp.latest_version ?? "";
          const versionLabel =
            rawVersionLabel.trim().toLowerCase() === "неизвестно"
              ? ""
              : rawVersionLabel.trim();
          const rebootSuffix = updatedApp.reboot_required
            ? " (требуется перезагрузка)"
            : "";
          let toastMessage: string;
          if (updatedApp.install_mode === "download") {
            toastMessage = versionLabel
              ? `${updatedApp.name} ${versionLabel} успешно скачано в Загрузки!`
              : `${updatedApp.name} успешно скачано в Загрузки!`;
          } else {
            const verb = wasNotInstalled ? "установлено" : "обновилось";
            toastMessage = versionLabel
              ? `${updatedApp.name} ${versionLabel} успешно ${verb}${rebootSuffix}!`
              : `${updatedApp.name} успешно ${verb}${rebootSuffix}!`;
          }
          pushToast(toastMessage);

          if (queuedByBatch && batchStopRequestedRef.current) {
            const cleared = clearQueuedTasks(undefined, true);
            batchStopRequestedRef.current = false;
            isBatchUpdateAllRef.current = false;
            if (cleared) {
              pushToast("Очередь обновлений остановлена", "neutral");
            }
            if (queueRef.current.length === 0) {
              break;
            }
          }
        } catch (err) {
          const failure = extractInstallFailure(err);
          setCancellingIds((prev) => {
            if (!prev[appId]) {
              return prev;
            }
            const next = { ...prev };
            delete next[appId];
            return next;
          });

          if (failure.cancelled) {
            const stopBatch =
              queuedByBatch &&
              (isBatchUpdateAllRef.current || batchStopRequestedRef.current);
            if (stopBatch) {
              clearQueuedTasks(appId, true);
              isBatchUpdateAllRef.current = false;
              batchStopRequestedRef.current = false;
            }
            setTaskStates((prev) => {
              const next = { ...prev };
              delete next[appId];
              return next;
            });
            const cancelToast =
              failure.cancel_reason === "install_cancelled"
                ? `Установка ${currentApp.name} отменена`
                : `Скачивание ${currentApp.name} отменено`;
            pushToast(cancelToast, "neutral");
            if (stopBatch && queueRef.current.length === 0) {
              break;
            }
            continue;
          }

          const allowFallback = targetTag === null;
          setTaskStates((prev) => ({
            ...prev,
            [appId]: {
              stage: "failed",
              downloadedBytes: 0,
              totalBytes: null,
              percent: null,
              statusMessage: null,
              errorMessage: failure.message,
              fallbackTag: allowFallback ? (failure.fallback_tag ?? null) : null,
              fallbackVersion: allowFallback ? (failure.fallback_version ?? null) : null,
            },
          }));

          if (queuedByBatch && batchStopRequestedRef.current) {
            const cleared = clearQueuedTasks(undefined, true);
            batchStopRequestedRef.current = false;
            isBatchUpdateAllRef.current = false;
            if (cleared) {
              pushToast("Очередь обновлений остановлена", "neutral");
            }
            if (queueRef.current.length === 0) {
              break;
            }
          }
        } finally {
          currentTaskRef.current = null;
        }
      }
    } finally {
      currentTaskRef.current = null;
      isBatchUpdateAllRef.current = false;
      batchStopRequestedRef.current = false;
      queueBusyRef.current = false;
      setIsQueueRunning(false);
      try {
        await invoke("finish_task_batch");
      } catch {
        // Не блокируем интерфейс.
      }
    }
  }, [askUserToCloseProcess, clearQueuedTasks, pushToast]);

  const enqueueInstallTasks = useCallback(
    (
      tasks: Array<Omit<QueuedInstallTask, "queuedByBatch">>,
      asUpdateAllBatch = false
    ) => {
      const pendingSet = new Set(queueRef.current.map((entry) => entry.appId));
      const added: string[] = [];

      for (const task of tasks) {
        if (!pendingSet.has(task.appId)) {
          pendingSet.add(task.appId);
          queueRef.current.push({ ...task, queuedByBatch: asUpdateAllBatch });
          added.push(task.appId);
        }
      }

      if (added.length === 0) {
        return;
      }

      if (!queueBusyRef.current) {
        isBatchUpdateAllRef.current = asUpdateAllBatch;
      } else if (asUpdateAllBatch) {
        isBatchUpdateAllRef.current = true;
      }

      setTaskStates((prev) => {
        const next = { ...prev };
        for (const id of added) {
          const existing = next[id];
          if (
            existing?.stage !== "downloading" &&
            existing?.stage !== "installing"
          ) {
            next[id] = {
              stage: "queued",
              downloadedBytes: 0,
              totalBytes: null,
              percent: null,
              statusMessage: null,
              errorMessage: null,
              fallbackTag: null,
              fallbackVersion: null,
            };
          }
        }
        return next;
      });

      void runQueue();
    },
    [runQueue]
  );

  const enqueueApps = useCallback(
    (appIds: string[], asUpdateAllBatch = false) => {
      enqueueInstallTasks(
        appIds.map((appId) => ({ appId, targetTag: null })),
        asUpdateAllBatch
      );
    },
    [enqueueInstallTasks]
  );

  const handleCancelDownload = useCallback(
    async (appId: string) => {
      setCancellingIds((prev) => ({ ...prev, [appId]: true }));
      const isBatch =
        isBatchUpdateAllRef.current &&
        currentTaskRef.current?.appId === appId &&
        currentTaskRef.current.queuedByBatch;
      const hasBatchQueued =
        isBatch &&
        queueRef.current.some(
          (entry) => entry.appId !== appId && entry.queuedByBatch
        );
      if (isBatch && hasBatchQueued) {
        batchStopRequestedRef.current = true;
      }

      try {
        const cancelled = await invoke<boolean>("cancel_download", { appId });
        if (isBatch) {
          clearQueuedTasks(appId, true);
        }
        if (!cancelled) {
          setCancellingIds((prev) => {
            if (!prev[appId]) {
              return prev;
            }
            const next = { ...prev };
            delete next[appId];
            return next;
          });
          if (isBatch && hasBatchQueued) {
            pushToast(
              "Текущая операция уже выполняется — следующие обновления из очереди запущены не будут",
              "neutral"
            );
          }
        }
      } catch {
        setCancellingIds((prev) => {
          if (!prev[appId]) {
            return prev;
          }
          const next = { ...prev };
          delete next[appId];
          return next;
        });
      }
    },
    [clearQueuedTasks, pushToast]
  );

  const handleInstallFallback = useCallback(
    (appId: string, fallbackTag: string) => {
      enqueueInstallTasks([{ appId, targetTag: fallbackTag }]);
    },
    [enqueueInstallTasks]
  );

  const handleCheckUpdates = async () => {
    if (isChecking || isInitialLoading || isQueueRunning) {
      return;
    }

    setIsChecking(true);
    setGlobalError(null);
    try {
      const data = await invoke<AppStatusDto[]>("check_updates");
      setApps(data);
      setHasChecked(true);
      setExpandedNotesById((prev) => {
        const next: Record<string, boolean> = {};
        for (const item of data) {
          if (item.status === "update_available" && prev[item.id]) {
            next[item.id] = true;
          }
        }
        return next;
      });
      setReleaseNotesById((prev) => {
        const next: Record<string, ReleaseNotesState> = {};
        for (const item of data) {
          const existing = prev[item.id];
          if (
            existing &&
            item.status === "update_available" &&
            existing.versionKey === buildNotesVersionKey(item)
          ) {
            next[item.id] = existing;
          }
        }
        return next;
      });
      setTranslationsById((prev) => {
        const next: Record<string, TranslationState> = {};
        for (const item of data) {
          const existing = prev[item.id];
          if (
            existing &&
            item.status === "update_available" &&
            existing.versionKey === buildNotesVersionKey(item)
          ) {
            next[item.id] = existing;
          }
        }
        return next;
      });
      setTaskStates((prev) => {
        const next: Record<string, AppTaskState> = {};
        for (const [id, st] of Object.entries(prev)) {
          if (st.stage !== "failed") {
            next[id] = st;
          }
        }
        return next;
      });
    } catch (err) {
      setGlobalError(
        typeof err === "string"
          ? err
          : "Не удалось выполнить проверку обновлений"
      );
    } finally {
      setIsChecking(false);
    }
  };

  const handleUpdateAll = () => {
    if (isChecking || isInitialLoading || isQueueRunning) {
      return;
    }
    const updatableIds = apps
      .filter((app) => app.status === "update_available")
      .map((app) => app.id);
    if (updatableIds.length > 0) {
      enqueueApps(updatableIds, true);
    }
  };

  const handleOpenSettings = () => {
    setSettingsError(null);
    setIsSettingsOpen(true);
  };

  const handleUpdateSettings = async (next: AppSettings) => {
    const previous = settings;
    settingsDirtyRef.current = true;
    setSettings(next);
    setSettingsError(null);
    setIsSavingSettings(true);
    try {
      const saved = await invoke<AppSettings>("save_app_settings", { settings: next });
      setSettings(saved);
    } catch (err) {
      setSettings(previous);
      setSettingsError(
        typeof err === "string" ? err : "Не удалось сохранить настройки"
      );
    } finally {
      setIsSavingSettings(false);
    }
  };

  const handleStartSelfUpdate = async () => {
    if (selfUpdateBusyRef.current) {
      return;
    }
    selfUpdateBusyRef.current = true;
    setSelfUpdateError(null);
    setIsCancellingSelfUpdate(false);
    setSelfUpdateTask({
      stage: "downloading",
      downloadedBytes: 0,
      totalBytes: null,
      percent: 0,
      message: "Подготовка загрузки…",
    });

    try {
      await invoke<boolean>("start_self_update");
    } catch (err) {
      selfUpdateBusyRef.current = false;
      const msg =
        typeof err === "string"
          ? err
          : "Не удалось загрузить или запустить обновление «Обновщика»";
      setSelfUpdateTask({
        stage: "failed",
        downloadedBytes: 0,
        totalBytes: null,
        percent: null,
        message: msg,
      });
    }
  };

  const handleCancelSelfUpdate = async () => {
    setIsCancellingSelfUpdate(true);
    try {
      const cancelled = await invoke<boolean>("cancel_self_update");
      if (!cancelled) {
        setIsCancellingSelfUpdate(false);
      }
    } catch {
      setIsCancellingSelfUpdate(false);
    }
  };

  const handleConfirmCloseProcess = async () => {
    if (!pendingPrompt || isClosingProcess) {
      return;
    }
    const { app, resolve } = pendingPrompt;
    setIsClosingProcess(true);
    setProcessCloseError(null);

    try {
      await invoke("close_process", { appId: app.id });
      setPendingPrompt(null);
      resolve(true);
    } catch (err) {
      setProcessCloseError(
        typeof err === "string"
          ? err
          : `Не удалось завершить процесс ${app.process_name}`
      );
    } finally {
      setIsClosingProcess(false);
    }
  };

  const handleCancelProcessPrompt = () => {
    if (!pendingPrompt || isClosingProcess) {
      return;
    }
    const { resolve } = pendingPrompt;
    setPendingPrompt(null);
    setProcessCloseError(null);
    resolve(false);
  };

  const handleOpenInFolder = useCallback(async (appId: string) => {
    try {
      await invoke("open_in_folder", { appId });
    } catch (err) {
      const failure = extractOpenFolderFailure(err);
      setTaskStates((prev) => ({
        ...prev,
        [appId]: {
          stage: "failed",
          downloadedBytes: 0,
          totalBytes: null,
          percent: null,
          statusMessage: null,
          errorMessage: failure.message,
          fallbackTag: null,
          fallbackVersion: null,
        },
      }));
      if (failure.code === "file_missing") {
        setApps((prev) =>
          prev.map((item) =>
            item.id === appId
              ? {
                  ...item,
                  download_file_path: null,
                  can_uninstall: false,
                  installed_version: null,
                  is_installed: false,
                  status: "not_installed",
                }
              : item
          )
        );
      }
    }
  }, []);

  const handleOpenHomepage = useCallback(async (url: string): Promise<boolean> => {
    setGlobalError(null);
    try {
      await invoke("open_external_url", { url });
      return true;
    } catch (err) {
      setGlobalError(
        typeof err === "string"
          ? err
          : "Не удалось открыть страницу программы в браузере"
      );
      return false;
    }
  }, []);

  const loadReleaseNotesForApp = useCallback(
    async (app: AppStatusDto, forceRefresh = false) => {
      const versionKey = buildNotesVersionKey(app);
      const existing = releaseNotesRef.current[app.id];
      if (
        !forceRefresh &&
        existing &&
        existing.versionKey === versionKey &&
        (existing.status === "loading" || existing.status === "loaded")
      ) {
        return;
      }

      const nextSeq = (notesRequestSeqRef.current[app.id] ?? 0) + 1;
      notesRequestSeqRef.current[app.id] = nextSeq;

      setReleaseNotesById((prev) => ({
        ...prev,
        [app.id]: {
          status: "loading",
          versionKey,
        },
      }));

      try {
        const notes = await invoke<ReleaseNotesDto>("get_release_notes", {
          appId: app.id,
          knownTag: app.latest_tag,
          knownVersion: app.latest_version,
        });
        if (notesRequestSeqRef.current[app.id] === nextSeq) {
          setReleaseNotesById((prev) => ({
            ...prev,
            [app.id]: {
              status: "loaded",
              versionKey,
              data: notes,
            },
          }));
        }
      } catch (err) {
        if (notesRequestSeqRef.current[app.id] === nextSeq) {
          const message =
            typeof err === "string"
              ? err
              : err instanceof Error && err.message
                ? err.message
                : "Не удалось загрузить список изменений";
          setReleaseNotesById((prev) => ({
            ...prev,
            [app.id]: {
              status: "error",
              versionKey,
              errorMessage: message,
            },
          }));
        }
      }
    },
    []
  );

  const handleToggleNotes = useCallback(
    (app: AppStatusDto) => {
      const nextOpen = !expandedNotesRef.current[app.id];
      expandedNotesRef.current = {
        ...expandedNotesRef.current,
        [app.id]: nextOpen,
      };
      setExpandedNotesById((prev) => ({
        ...prev,
        [app.id]: nextOpen,
      }));
      if (nextOpen) {
        void loadReleaseNotesForApp(app, false);
      }
    },
    [loadReleaseNotesForApp]
  );

  const handleRetryNotes = useCallback(
    (app: AppStatusDto) => {
      void loadReleaseNotesForApp(app, true);
    },
    [loadReleaseNotesForApp]
  );

  const requestTranslation = useCallback(
    async (app: AppStatusDto, sourceMarkdown: string, forceRetry: boolean) => {
      const versionKey = buildNotesVersionKey(app);
      const inFlightKey = JSON.stringify([app.id, versionKey]);
      if (translationInFlightRef.current.has(inFlightKey)) {
        return;
      }

      const existing = translationsRef.current[app.id];
      if (
        !forceRetry &&
        existing &&
        existing.versionKey === versionKey &&
        existing.status === "translated" &&
        existing.translatedText
      ) {
        const nextShow = !existing.showTranslated;
        setTranslationsById((prev) => ({
          ...prev,
          [app.id]: {
            ...existing,
            showTranslated: nextShow,
          },
        }));
        return;
      }

      translationInFlightRef.current.add(inFlightKey);
      const nextSeq = (translationRequestSeqRef.current[app.id] ?? 0) + 1;
      translationRequestSeqRef.current[app.id] = nextSeq;

      setTranslationsById((prev) => ({
        ...prev,
        [app.id]: {
          status: "loading",
          versionKey,
          showTranslated: false,
        },
      }));

      try {
        const translatedText = await invoke<string>("translate_release_notes", {
          appId: app.id,
          versionKey,
          text: sourceMarkdown,
        });
        const latestApp = appsRef.current.find((item) => item.id === app.id);
        const versionMatches =
          !latestApp || buildNotesVersionKey(latestApp) === versionKey;
        if (translationRequestSeqRef.current[app.id] === nextSeq && versionMatches) {
          setTranslationsById((prev) => ({
            ...prev,
            [app.id]: {
              status: "translated",
              versionKey,
              showTranslated: true,
              translatedText,
            },
          }));
        }
      } catch (err) {
        const latestApp = appsRef.current.find((item) => item.id === app.id);
        const versionMatches =
          !latestApp || buildNotesVersionKey(latestApp) === versionKey;
        if (translationRequestSeqRef.current[app.id] === nextSeq && versionMatches) {
          const message =
            typeof err === "string"
              ? err
              : err instanceof Error && err.message
                ? err.message
                : "Не удалось перевести автоматически";
          setTranslationsById((prev) => ({
            ...prev,
            [app.id]: {
              status: "error",
              versionKey,
              showTranslated: false,
              errorMessage: message,
            },
          }));
        }
      } finally {
        translationInFlightRef.current.delete(inFlightKey);
      }
    },
    []
  );

  const handleToggleTranslate = useCallback(
    (app: AppStatusDto, sourceMarkdown: string) => {
      void requestTranslation(app, sourceMarkdown, false);
    },
    [requestTranslation]
  );

  const handleRetryTranslate = useCallback(
    (app: AppStatusDto, sourceMarkdown: string) => {
      void requestTranslation(app, sourceMarkdown, true);
    },
    [requestTranslation]
  );

  const handleOpenInGoogleTranslate = useCallback(
    async (sourceMarkdown: string) => {
      const targetUrl = `https://translate.google.com/?sl=auto&tl=ru&text=${encodeURIComponent(sourceMarkdown)}`;
      if (targetUrl.length <= GOOGLE_TRANSLATE_URL_LIMIT) {
        await handleOpenHomepage(targetUrl);
        return;
      }

      let copied = false;
      try {
        await navigator.clipboard.writeText(sourceMarkdown);
        copied = true;
      } catch {
        copied = legacyCopyText(sourceMarkdown);
      }

      const opened = await handleOpenHomepage("https://translate.google.com/?sl=auto&tl=ru");
      if (!opened) {
        return;
      }
      if (copied) {
        pushToast(
          "Текст слишком длинный — скопирован в буфер обмена, просто нажмите Ctrl+V в переводчике",
          "neutral"
        );
      } else {
        pushToast(
          "Текст слишком длинный — не удалось скопировать автоматически, скопируйте вручную и нажмите Ctrl+V",
          "neutral"
        );
      }
    },
    [handleOpenHomepage, pushToast]
  );

  const handleOpenLogModal = useCallback(async (contextError?: string | null) => {
    const requestId = ++logRequestIdRef.current;
    const cleanContext = contextError?.trim() || null;

    setLogContextError(cleanContext);
    setLogLoadError(null);
    setLogExportError(null);
    setLogContent("");
    setIsLogLoading(true);
    setIsLogModalOpen(true);

    try {
      const text = await invoke<string>("read_app_log");
      if (requestId === logRequestIdRef.current) {
        setLogContent(text);
      }
    } catch (err) {
      if (requestId === logRequestIdRef.current) {
        setLogLoadError(
          typeof err === "string"
            ? err
            : err instanceof Error && err.message
              ? err.message
              : "Не удалось прочитать файл диагностического лога"
        );
      }
    } finally {
      if (requestId === logRequestIdRef.current) {
        setIsLogLoading(false);
      }
    }
  }, []);

  const handleCloseLogModal = useCallback(() => {
    logRequestIdRef.current += 1;
    setIsLogModalOpen(false);
    setLogExportError(null);
  }, []);

  const handleDownloadLog = useCallback(
    async (frontendError?: string | null) => {
      if (exportingLogRef.current) {
        return;
      }

      exportingLogRef.current = true;
      setIsExportingLog(true);
      setLogExportError(null);

      try {
        const cleanError = frontendError?.trim() || null;
        const result = await invoke<ExportedLogFileDto>("export_log_to_downloads", {
          frontendError: cleanError,
        });
        pushToast(`Лог сохранён в Загрузки: ${result.file_name}`);
      } catch (err) {
        const message =
          typeof err === "string"
            ? err
            : err instanceof Error && err.message
              ? err.message
              : "Не удалось сохранить диагностический лог в Загрузки";
        if (isLogModalOpenRef.current) {
          setLogExportError(message);
        } else {
          setGlobalError(message);
        }
      } finally {
        exportingLogRef.current = false;
        setIsExportingLog(false);
      }
    },
    [pushToast]
  );

  const handleUninstall = useCallback(
    async (appId: string) => {
      if (queueBusyRef.current || isChecking || isInitialLoading) {
        return;
      }

      const currentApp = appsRef.current.find((item) => item.id === appId);
      if (!currentApp) {
        return;
      }

      queueBusyRef.current = true;
      setIsQueueRunning(true);

      try {
        const runningProcesses = await invoke<string[]>("check_process_running", {
          appId,
        });
        if (runningProcesses.length > 0) {
          const confirmed = await askUserToCloseProcess(
            currentApp,
            runningProcesses,
            "uninstall"
          );
          if (!confirmed) {
            return;
          }
        }

        const initialStatus =
          currentApp.is_interactive_installer && currentApp.install_mode !== "download"
            ? "Открыт мастер удаления…"
            : "Удаление…";

        setTaskStates((prev) => ({
          ...prev,
          [appId]: {
            stage: "uninstalling",
            downloadedBytes: 0,
            totalBytes: null,
            percent: null,
            statusMessage: initialStatus,
            errorMessage: null,
            fallbackTag: null,
            fallbackVersion: null,
          },
        }));

        const updatedApp = await invoke<AppStatusDto>("uninstall_app", {
          appId,
          knownTag: currentApp.latest_tag,
        });

        setApps((prev) =>
          prev.map((item) => (item.id === updatedApp.id ? updatedApp : item))
        );
        setExpandedNotesById((prev) => {
          if (!prev[updatedApp.id]) {
            return prev;
          }
          const next = { ...prev };
          delete next[updatedApp.id];
          return next;
        });
        setTaskStates((prev) => {
          const next = { ...prev };
          delete next[appId];
          return next;
        });
        const rebootSuffix = updatedApp.reboot_required
          ? " (требуется перезагрузка)"
          : "";
        pushToast(`${updatedApp.name} успешно удалено${rebootSuffix}!`);
      } catch (err) {
        const msg =
          typeof err === "string"
            ? err
            : `Не удалось удалить «${currentApp.name}»`;
        setTaskStates((prev) => ({
          ...prev,
          [appId]: {
            stage: "failed",
            downloadedBytes: 0,
            totalBytes: null,
            percent: null,
            statusMessage: null,
            errorMessage: msg,
            fallbackTag: null,
            fallbackVersion: null,
          },
        }));
      } finally {
        queueBusyRef.current = false;
        if (queueRef.current.length > 0) {
          void runQueue();
        } else {
          setIsQueueRunning(false);
        }
      }
    },
    [askUserToCloseProcess, isChecking, isInitialLoading, pushToast, runQueue]
  );

  const counts = useMemo(
    () => ({
      all: apps.length,
      installed: apps.filter((a) => a.is_installed).length,
      updates: apps.filter((a) => a.status === "update_available").length,
    }),
    [apps]
  );

  const filteredApps = useMemo(() => {
    const query = searchQuery.trim().toLowerCase();

    return apps.filter((app) => {
      if (activeTab === "installed" && !app.is_installed) {
        return false;
      }
      if (activeTab === "updates" && app.status !== "update_available") {
        return false;
      }
      if (!query) {
        return true;
      }
      return (
        app.name.toLowerCase().includes(query) ||
        app.description.toLowerCase().includes(query) ||
        app.category.toLowerCase().includes(query) ||
        app.source_label.toLowerCase().includes(query) ||
        app.repo.toLowerCase().includes(query)
      );
    });
  }, [apps, activeTab, searchQuery]);

  const handleTabKeyDown = (
    event: React.KeyboardEvent<HTMLButtonElement>,
    index: number
  ) => {
    let nextIndex: number | null = null;
    if (event.key === "ArrowRight") {
      nextIndex = (index + 1) % FILTER_TABS.length;
    } else if (event.key === "ArrowLeft") {
      nextIndex = (index - 1 + FILTER_TABS.length) % FILTER_TABS.length;
    } else if (event.key === "Home") {
      nextIndex = 0;
    } else if (event.key === "End") {
      nextIndex = FILTER_TABS.length - 1;
    }

    if (nextIndex !== null) {
      event.preventDefault();
      const targetTab = FILTER_TABS[nextIndex];
      setActiveTab(targetTab.id);
      const nextBtn = tabRefs.current[nextIndex];
      nextBtn?.focus();
      nextBtn?.scrollIntoView({ block: "nearest", inline: "nearest" });
    }
  };

  const checkDisabled = isChecking || isInitialLoading || isQueueRunning;
  const updateAllDisabled =
    counts.updates === 0 || isChecking || isInitialLoading || isQueueRunning;

  return (
    <div className="mx-auto flex min-h-screen w-full max-w-5xl flex-col gap-4 px-[clamp(1rem,3vw,2rem)] py-[clamp(1.25rem,2.5vw,2rem)] pb-20">
      <header className="flex flex-col gap-3 border-b border-[#2e2e2e] pb-4 sm:flex-row sm:items-center sm:justify-between">
        <div className="min-w-0 space-y-0.5">
          <h1 className="text-[clamp(1.2rem,1.05rem+0.6vw,1.5rem)] font-semibold tracking-tight text-[#f5f5f5]">
            Обновщик
          </h1>
          <p
            className="text-xs text-[#a6a6a6]"
            aria-live="polite"
            aria-atomic="true"
          >
            {isInitialLoading
              ? "Сканирование установленных программ…"
              : formatSummary(apps, hasChecked, isQueueRunning, globalError !== null)}
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            onClick={handleUpdateAll}
            aria-disabled={updateAllDisabled}
            className={`win-btn inline-flex min-h-9 items-center justify-center gap-1.5 rounded-md border px-3.5 py-2 text-sm font-medium transition-colors ${
              updateAllDisabled
                ? "cursor-default border-[#333333] bg-[#242424] text-[#757575]"
                : "cursor-pointer border-[#3f3f3f] bg-[#2d2d2d] text-[#f3f3f3] hover:bg-[#383838] active:bg-[#2a2a2a]"
            }`}
          >
            <ArrowDownToLine className="h-4 w-4 shrink-0" aria-hidden="true" />
            <span>
              {counts.updates > 0
                ? `Обновить всё (${counts.updates})`
                : "Обновить всё"}
            </span>
          </button>

          <button
            type="button"
            onClick={handleCheckUpdates}
            aria-disabled={checkDisabled}
            aria-busy={isChecking}
            className={`win-btn inline-flex min-h-9 items-center justify-center gap-2 rounded-md px-4 py-2 text-sm font-medium transition-colors ${
              checkDisabled
                ? "cursor-default bg-[#2d4a57] text-[#a9cfe0]"
                : "cursor-pointer bg-[#60cdff] text-[#001f2b] hover:bg-[#77d4ff] active:bg-[#4cbbe8]"
            }`}
          >
            <RefreshCw
              className={`h-4 w-4 shrink-0 ${isChecking ? "animate-spin" : ""}`}
              aria-hidden="true"
            />
            <span>{isChecking ? "Проверка…" : "Проверить обновления"}</span>
          </button>

          <button
            type="button"
            onClick={handleOpenSettings}
            title="Настройки"
            aria-label={
              selfUpdateInfo?.has_update
                ? "Настройки — доступно обновление Обновщика"
                : "Настройки"
            }
            className="win-btn relative inline-flex h-9 w-9 shrink-0 cursor-pointer items-center justify-center rounded-md border border-[#3f3f3f] bg-[#2d2d2d] text-[#e6e6e6] transition-colors hover:bg-[#383838] active:bg-[#2a2a2a]"
          >
            <Settings className="h-4 w-4 shrink-0" aria-hidden="true" />
            {selfUpdateInfo?.has_update && (
              <span
                aria-hidden="true"
                className="absolute top-1.5 right-1.5 h-2 w-2 rounded-full bg-[#60cdff] ring-2 ring-[#2d2d2d]"
              />
            )}
          </button>
        </div>
      </header>

      <div className="flex min-w-0 flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <div
          role="tablist"
          aria-label="Фильтр программ"
          className="flex min-w-0 items-center gap-1 overflow-x-auto border-b border-[#2c2c2c] sm:border-b-0"
        >
          {FILTER_TABS.map((tab, index) => {
            const selected = activeTab === tab.id;
            return (
              <button
                key={tab.id}
                ref={(el) => {
                  tabRefs.current[index] = el;
                }}
                type="button"
                role="tab"
                id={`tab-${tab.id}`}
                aria-controls={`tabpanel-${tab.id}`}
                aria-selected={selected}
                tabIndex={selected ? 0 : -1}
                onClick={() => {
                  setActiveTab(tab.id);
                  tabRefs.current[index]?.scrollIntoView({
                    block: "nearest",
                    inline: "nearest",
                  });
                }}
                onKeyDown={(e) => handleTabKeyDown(e, index)}
                className={`win-tab shrink-0 cursor-pointer px-3 py-2 text-xs font-medium whitespace-nowrap transition-colors ${
                  selected
                    ? "text-[#f5f5f5]"
                    : "text-[#9c9c9c] hover:text-[#dcdcdc]"
                }`}
              >
                {tab.label} ({counts[tab.id]})
              </button>
            );
          })}
        </div>

        <div className="relative w-full sm:w-[clamp(13rem,24vw,18rem)]">
          <Search
            className="pointer-events-none absolute top-1/2 left-3 h-3.5 w-3.5 -translate-y-1/2 text-[#8f8f8f]"
            aria-hidden="true"
          />
          <input
            type="search"
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            placeholder="Поиск программ…"
            aria-label="Поиск по каталогу программ"
            className="h-8 w-full rounded-md border border-[#3a3a3a] bg-[#242424] pr-8 pl-8 text-xs text-[#f3f3f3] placeholder-[#808080] transition-colors focus:border-[#60cdff]"
          />
          {searchQuery && (
            <button
              type="button"
              onClick={() => setSearchQuery("")}
              aria-label="Очистить поиск"
              className="absolute top-1/2 right-1.5 flex h-5 w-5 -translate-y-1/2 cursor-pointer items-center justify-center rounded text-[#a0a0a0] hover:bg-[#343434] hover:text-[#f3f3f3]"
            >
              <X className="h-3.5 w-3.5" aria-hidden="true" />
            </button>
          )}
        </div>
      </div>

      <main className="min-w-0 flex-1 space-y-3">
        {globalError && (
          <div
            role="alert"
            className="flex flex-col gap-3 rounded-lg border border-[#6b343d] bg-[#3a1f24] px-4 py-3 text-sm break-words text-[#ffb3ba] sm:flex-row sm:items-center sm:justify-between"
          >
            <div className="flex min-w-0 items-start gap-2.5">
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
              <span className="min-w-0 break-words">{globalError}</span>
            </div>

            {!isInitialLoading && (
              <div className="flex flex-wrap items-center gap-2 self-start sm:self-center">
                <button
                  type="button"
                  onClick={() => void loadLocalStatus()}
                  className="win-btn inline-flex shrink-0 cursor-pointer items-center justify-center gap-1.5 rounded-md border border-[#8a4550] bg-[#4c262d] px-3 py-1.5 text-xs font-medium text-[#ffd4d8] transition-colors hover:bg-[#5c2e37]"
                >
                  <RotateCcw className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                  <span>Повторить сканирование</span>
                </button>

                <button
                  type="button"
                  onClick={() => void handleOpenLogModal(globalError)}
                  className="win-btn inline-flex shrink-0 cursor-pointer items-center justify-center gap-1.5 rounded-md border border-[#8a4550] bg-[#4c262d] px-3 py-1.5 text-xs font-medium text-[#ffd4d8] transition-colors hover:bg-[#5c2e37]"
                >
                  <FileText className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                  <span>Посмотреть лог</span>
                </button>

                <button
                  type="button"
                  onClick={() => void handleDownloadLog(globalError)}
                  aria-disabled={isExportingLog}
                  className={`win-btn inline-flex shrink-0 items-center justify-center gap-1.5 rounded-md border border-[#8a4550] bg-[#4c262d] px-3 py-1.5 text-xs font-medium text-[#ffd4d8] transition-colors ${
                    isExportingLog
                      ? "cursor-default opacity-60"
                      : "cursor-pointer hover:bg-[#5c2e37]"
                  }`}
                >
                  <Download className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                  <span>Скачать лог</span>
                </button>
              </div>
            )}
          </div>
        )}

        <div
          id={`tabpanel-${activeTab}`}
          role="tabpanel"
          aria-labelledby={`tab-${activeTab}`}
          className="space-y-3"
        >
          {isInitialLoading ? (
            <div className="rounded-lg border border-[#383838] bg-[#252525] px-4 py-8 text-center text-sm text-[#a6a6a6]">
              Чтение реестра Windows…
            </div>
          ) : filteredApps.length === 0 ? (
            <div className="space-y-3 rounded-lg border border-[#383838] bg-[#252525] px-4 py-8 text-center text-sm text-[#a6a6a6]">
              <p>
                {globalError && apps.length === 0
                  ? "Не удалось загрузить каталог программ."
                  : searchQuery.trim()
                    ? "По вашему запросу ничего не найдено"
                    : activeTab === "updates"
                      ? "Доступных обновлений пока нет"
                      : "В этой категории нет программ"}
              </p>
              {globalError && apps.length === 0 && (
                <button
                  type="button"
                  onClick={() => void loadLocalStatus()}
                  className="win-btn inline-flex cursor-pointer items-center justify-center gap-1.5 rounded-md border border-[#474747] bg-[#303030] px-3.5 py-1.5 text-xs font-medium text-[#f0f0f0] transition-colors hover:bg-[#3a3a3a]"
                >
                  <RotateCcw className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                  <span>Повторить сканирование</span>
                </button>
              )}
            </div>
          ) : (
            <ul className="space-y-2.5">
              {filteredApps.map((app) => {
                const versionKey = buildNotesVersionKey(app);
                const candidateNotes = releaseNotesById[app.id];
                const matchingNotes =
                  candidateNotes?.versionKey === versionKey
                    ? candidateNotes
                    : undefined;
                const candidateTranslation = translationsById[app.id];
                const matchingTranslation =
                  candidateTranslation?.versionKey === versionKey
                    ? candidateTranslation
                    : undefined;
                return (
                  <AppCard
                    key={app.id}
                    app={app}
                    task={taskStates[app.id]}
                    isQueueBusy={isQueueRunning}
                    isCancelling={Boolean(cancellingIds[app.id])}
                    isExportingLog={isExportingLog}
                    isNotesOpen={Boolean(expandedNotesById[app.id])}
                    notesState={matchingNotes}
                    translationState={matchingTranslation}
                    onInstallOrUpdate={(id) => enqueueApps([id])}
                    onCancelDownload={(id) => void handleCancelDownload(id)}
                    onInstallFallback={(id, fallbackTag) =>
                      handleInstallFallback(id, fallbackTag)
                    }
                    onUninstall={(id) => void handleUninstall(id)}
                    onOpenInFolder={(id) => void handleOpenInFolder(id)}
                    onOpenHomepage={(url) => void handleOpenHomepage(url)}
                    onViewLog={(errorMsg) => void handleOpenLogModal(errorMsg)}
                    onDownloadLog={(errorMsg) => void handleDownloadLog(errorMsg)}
                    onToggleNotes={(targetApp) => handleToggleNotes(targetApp)}
                    onRetryNotes={(targetApp) => handleRetryNotes(targetApp)}
                    onToggleTranslate={(targetApp, srcText) =>
                      handleToggleTranslate(targetApp, srcText)
                    }
                    onRetryTranslate={(targetApp, srcText) =>
                      handleRetryTranslate(targetApp, srcText)
                    }
                    onOpenInGoogleTranslate={(srcText) =>
                      void handleOpenInGoogleTranslate(srcText)
                    }
                  />
                );
              })}
            </ul>
          )}
        </div>
      </main>

      <ToastStack toasts={toasts} onDismiss={dismissToast} />

      <LogViewerModal
        isOpen={isLogModalOpen}
        logContent={logContent}
        isLoading={isLogLoading}
        loadError={logLoadError}
        contextError={logContextError}
        isExporting={isExportingLog}
        exportError={logExportError}
        onDownload={() => void handleDownloadLog(logContextError)}
        onClose={handleCloseLogModal}
      />

      <SettingsModal
        isOpen={isSettingsOpen}
        appVersion={appVersion}
        settings={settings}
        isSavingSettings={isSavingSettings}
        settingsError={settingsError}
        selfUpdateInfo={selfUpdateInfo}
        isCheckingSelfUpdate={isCheckingSelfUpdate}
        selfUpdateError={selfUpdateError}
        selfUpdateTask={selfUpdateTask}
        isCancellingSelfUpdate={isCancellingSelfUpdate}
        onUpdateSettings={(next) => void handleUpdateSettings(next)}
        onCheckSelfUpdate={() => void runSelfUpdateCheck(false)}
        onStartSelfUpdate={() => void handleStartSelfUpdate()}
        onCancelSelfUpdate={() => void handleCancelSelfUpdate()}
        onOpenExternalUrl={(url) => void handleOpenHomepage(url)}
        onClose={() => setIsSettingsOpen(false)}
      />

      <ProcessConfirmDialog
        app={pendingPrompt?.app ?? null}
        runningProcesses={pendingPrompt?.runningProcesses}
        actionKind={pendingPrompt?.actionKind}
        isClosingProcess={isClosingProcess}
        errorMessage={processCloseError}
        onConfirmCloseAndContinue={() => void handleConfirmCloseProcess()}
        onCancel={handleCancelProcessPrompt}
      />
    </div>
  );
}

export default App;
