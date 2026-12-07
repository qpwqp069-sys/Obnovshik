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
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AppCard } from "./components/AppCard";
import { LogViewerModal } from "./components/LogViewerModal";
import {
  ProcessConfirmDialog,
  type ProcessActionKind,
} from "./components/ProcessConfirmDialog";
import { ToastStack } from "./components/ToastStack";
import type {
  AppStatusDto,
  AppTaskState,
  ExportedLogFileDto,
  FilterTab,
  InstallProgressEvent,
  SuccessToastItem,
} from "./types/app";

interface PendingProcessPrompt {
  app: AppStatusDto;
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

  const installedCount = apps.filter((a) => a.status !== "not_installed").length;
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
  const [isQueueRunning, setIsQueueRunning] = useState(false);
  const [pendingPrompt, setPendingPrompt] = useState<PendingProcessPrompt | null>(null);
  const [isClosingProcess, setIsClosingProcess] = useState(false);
  const [processCloseError, setProcessCloseError] = useState<string | null>(null);
  const [toasts, setToasts] = useState<SuccessToastItem[]>([]);

  const [isLogModalOpen, setIsLogModalOpen] = useState(false);
  const [logContent, setLogContent] = useState("");
  const [isLogLoading, setIsLogLoading] = useState(false);
  const [logLoadError, setLogLoadError] = useState<string | null>(null);
  const [logContextError, setLogContextError] = useState<string | null>(null);
  const [isExportingLog, setIsExportingLog] = useState(false);
  const [logExportError, setLogExportError] = useState<string | null>(null);

  const queueRef = useRef<string[]>([]);
  const queueBusyRef = useRef(false);
  const appsRef = useRef<AppStatusDto[]>([]);
  const tabRefs = useRef<(HTMLButtonElement | null)[]>([]);
  const scanRequestIdRef = useRef(0);
  const toastCounterRef = useRef(0);
  const toastTimersRef = useRef<Set<number>>(new Set());
  const exportingLogRef = useRef(false);
  const logRequestIdRef = useRef(0);
  const isLogModalOpenRef = useRef(false);

  useEffect(() => {
    isLogModalOpenRef.current = isLogModalOpen;
  }, [isLogModalOpen]);

  useEffect(() => {
    appsRef.current = apps;
  }, [apps]);

  useEffect(() => {
    const timers = toastTimersRef.current;
    return () => {
      for (const timerId of timers) {
        window.clearTimeout(timerId);
      }
      timers.clear();
    };
  }, []);

  const pushToast = useCallback((message: string) => {
    const id = ++toastCounterRef.current;
    setToasts((prev) => [...prev, { id, message, isClosing: false }].slice(-4));

    const fadeTimer = window.setTimeout(() => {
      toastTimersRef.current.delete(fadeTimer);
      setToasts((prev) =>
        prev.map((item) => (item.id === id ? { ...item, isClosing: true } : item))
      );
    }, 4100);
    toastTimersRef.current.add(fadeTimer);

    const removeTimer = window.setTimeout(() => {
      toastTimersRef.current.delete(removeTimer);
      setToasts((prev) => prev.filter((item) => item.id !== id));
    }, 4500);
    toastTimersRef.current.add(removeTimer);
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
    let unlisten: (() => void) | undefined;

    void listen<InstallProgressEvent>("install-progress", (event) => {
      const payload = event.payload;
      setTaskStates((prev) => {
        if (payload.stage === "completed") {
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
          },
        };
      });
    }).then((fn) => {
      unlisten = fn;
    });

    return () => {
      if (unlisten) {
        unlisten();
      }
    };
  }, []);

  const askUserToCloseProcess = useCallback(
    (app: AppStatusDto, actionKind: ProcessActionKind): Promise<boolean> => {
      setProcessCloseError(null);
      setIsClosingProcess(false);
      return new Promise((resolve) => {
        setPendingPrompt({ app, actionKind, resolve });
      });
    },
    []
  );

  const runQueue = useCallback(async () => {
    if (queueBusyRef.current) {
      return;
    }

    queueBusyRef.current = true;
    setIsQueueRunning(true);

    try {
      while (queueRef.current.length > 0) {
        const appId = queueRef.current.shift();
        if (!appId) {
          continue;
        }

        const currentApp = appsRef.current.find((item) => item.id === appId);
        if (!currentApp) {
          continue;
        }

        const wasNotInstalled = currentApp.status === "not_installed";

        try {
          const running = await invoke<boolean>("check_process_running", { appId });
          if (running) {
            const actionKind: ProcessActionKind = wasNotInstalled ? "install" : "update";
            const confirmed = await askUserToCloseProcess(currentApp, actionKind);
            if (!confirmed) {
              setTaskStates((prev) => {
                const next = { ...prev };
                delete next[appId];
                return next;
              });
              continue;
            }
          }

          const updatedApp = await invoke<AppStatusDto>("install_or_update_app", {
            appId,
            knownTag: currentApp.latest_tag,
          });

          setApps((prev) =>
            prev.map((item) => (item.id === updatedApp.id ? updatedApp : item))
          );

          const versionLabel =
            updatedApp.installed_version ?? updatedApp.latest_version ?? "";
          let toastMessage: string;
          if (updatedApp.install_mode === "download") {
            toastMessage = versionLabel
              ? `${updatedApp.name} ${versionLabel} успешно скачано в Загрузки!`
              : `${updatedApp.name} успешно скачано в Загрузки!`;
          } else {
            const verb = wasNotInstalled ? "установлено" : "обновилось";
            toastMessage = versionLabel
              ? `${updatedApp.name} ${versionLabel} успешно ${verb}!`
              : `${updatedApp.name} успешно ${verb}!`;
          }
          pushToast(toastMessage);
        } catch (err) {
          const msg =
            typeof err === "string"
              ? err
              : "Не удалось установить обновление программы";
          setTaskStates((prev) => ({
            ...prev,
            [appId]: {
              stage: "failed",
              downloadedBytes: 0,
              totalBytes: null,
              percent: null,
              statusMessage: null,
              errorMessage: msg,
            },
          }));
        }
      }
    } finally {
      queueBusyRef.current = false;
      setIsQueueRunning(false);
    }
  }, [askUserToCloseProcess, pushToast]);

  const enqueueApps = useCallback(
    (appIds: string[]) => {
      const pendingSet = new Set(queueRef.current);
      const added: string[] = [];

      for (const id of appIds) {
        if (!pendingSet.has(id)) {
          pendingSet.add(id);
          queueRef.current.push(id);
          added.push(id);
        }
      }

      if (added.length === 0) {
        return;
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
            };
          }
        }
        return next;
      });

      void runQueue();
    },
    [runQueue]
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
      enqueueApps(updatableIds);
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
      const msg =
        typeof err === "string"
          ? err
          : "Не удалось открыть папку с загруженным файлом";
      setTaskStates((prev) => ({
        ...prev,
        [appId]: {
          stage: "failed",
          downloadedBytes: 0,
          totalBytes: null,
          percent: null,
          statusMessage: null,
          errorMessage: msg,
        },
      }));
      if (msg.includes("не найден")) {
        setApps((prev) =>
          prev.map((item) =>
            item.id === appId
              ? {
                  ...item,
                  download_file_path: null,
                  can_uninstall: false,
                  installed_version: null,
                  registry_source: null,
                  status: "not_installed",
                }
              : item
          )
        );
      }
    }
  }, []);

  const handleOpenHomepage = useCallback(async (url: string) => {
    setGlobalError(null);
    try {
      await invoke("open_external_url", { url });
    } catch (err) {
      setGlobalError(
        typeof err === "string"
          ? err
          : "Не удалось открыть страницу программы в браузере"
      );
    }
  }, []);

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
        const running = await invoke<boolean>("check_process_running", { appId });
        if (running) {
          const confirmed = await askUserToCloseProcess(currentApp, "uninstall");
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
          },
        }));

        const updatedApp = await invoke<AppStatusDto>("uninstall_app", {
          appId,
          knownTag: currentApp.latest_tag,
        });

        setApps((prev) =>
          prev.map((item) => (item.id === updatedApp.id ? updatedApp : item))
        );
        setTaskStates((prev) => {
          const next = { ...prev };
          delete next[appId];
          return next;
        });
        pushToast(`${updatedApp.name} успешно удалено!`);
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
          },
        }));
      } finally {
        queueBusyRef.current = false;
        setIsQueueRunning(false);
      }
    },
    [askUserToCloseProcess, isChecking, isInitialLoading, pushToast]
  );

  const counts = useMemo(() => {
    const installed = apps.filter((a) => a.status !== "not_installed").length;
    const updates = apps.filter((a) => a.status === "update_available").length;
    return {
      all: apps.length,
      installed,
      updates,
    };
  }, [apps]);

  const filteredApps = useMemo(() => {
    const query = searchQuery.trim().toLowerCase();

    return apps.filter((app) => {
      if (activeTab === "installed" && app.status === "not_installed") {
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
      tabRefs.current[nextIndex]?.focus();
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
                aria-selected={selected}
                tabIndex={selected ? 0 : -1}
                onClick={() => setActiveTab(tab.id)}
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

        <div role="tabpanel" aria-labelledby={`tab-${activeTab}`}>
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
              {filteredApps.map((app) => (
                <AppCard
                  key={app.id}
                  app={app}
                  task={taskStates[app.id]}
                  isQueueBusy={isQueueRunning}
                  isExportingLog={isExportingLog}
                  onInstallOrUpdate={(id) => enqueueApps([id])}
                  onUninstall={(id) => void handleUninstall(id)}
                  onOpenInFolder={(id) => void handleOpenInFolder(id)}
                  onOpenHomepage={(url) => void handleOpenHomepage(url)}
                  onViewLog={(errorMsg) => void handleOpenLogModal(errorMsg)}
                  onDownloadLog={(errorMsg) => void handleDownloadLog(errorMsg)}
                />
              ))}
            </ul>
          )}
        </div>
      </main>

      <ToastStack toasts={toasts} />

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

      <ProcessConfirmDialog
        app={pendingPrompt?.app ?? null}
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
