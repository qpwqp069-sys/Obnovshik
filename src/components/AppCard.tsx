import {
  AlertCircle,
  ArrowDownToLine,
  ArrowUpCircle,
  CheckCircle2,
  ChevronDown,
  CircleSlash,
  Clock,
  Download,
  ExternalLink,
  FileText,
  FolderOpen,
  HardDrive,
  Info,
  Languages,
  Loader2,
  RotateCcw,
  Trash2,
} from "lucide-react";
import { useEffect, useId, useRef, useState } from "react";
import type {
  AppStatusDto,
  AppTaskState,
  ReleaseNotesState,
  TranslationState,
  UpdateStatus,
} from "../types/app";
import { MarkdownNotes, shouldShowTranslateButton } from "./MarkdownNotes";

interface AppCardProps {
  app: AppStatusDto;
  task?: AppTaskState;
  isQueueBusy: boolean;
  isCancelling: boolean;
  isExportingLog: boolean;
  isNotesOpen: boolean;
  notesState?: ReleaseNotesState;
  translationState?: TranslationState;
  onInstallOrUpdate: (appId: string) => void;
  onCancelDownload: (appId: string) => void;
  onInstallFallback: (appId: string, fallbackTag: string) => void;
  onUninstall: (appId: string) => void;
  onOpenInFolder: (appId: string) => void;
  onOpenHomepage: (url: string) => void;
  onViewLog: (errorMessage: string) => void;
  onDownloadLog: (errorMessage: string) => void;
  onToggleNotes: (app: AppStatusDto) => void;
  onRetryNotes: (app: AppStatusDto) => void;
  onToggleTranslate: (app: AppStatusDto, sourceMarkdown: string) => void;
  onRetryTranslate: (app: AppStatusDto, sourceMarkdown: string) => void;
  onOpenInGoogleTranslate: (sourceMarkdown: string) => void;
}

interface StatusBadgeConfig {
  label: string;
  badgeClass: string;
  Icon: typeof CheckCircle2;
}

const UNINSTALL_CONFIRM_TIMEOUT_MS = 4000;

function getStatusBadge(app: AppStatusDto): StatusBadgeConfig {
  const isDownloadMode = app.install_mode === "download";
  const map: Record<UpdateStatus, StatusBadgeConfig> = {
    not_installed: {
      label: "Не установлено",
      badgeClass: "bg-[#2e2e2e] text-[#c2c2c2] border-[#454545]",
      Icon: CircleSlash,
    },
    unchecked: {
      label: isDownloadMode ? "Скачано" : "Не проверялось",
      badgeClass: "bg-[#2e2e2e] text-[#d4d4d4] border-[#454545]",
      Icon: HardDrive,
    },
    up_to_date: {
      label: "Актуально",
      badgeClass: "bg-[#193326] text-[#7ae0a8] border-[#2b6345]",
      Icon: CheckCircle2,
    },
    update_available: {
      label: `Доступно обновление (${app.installed_version ?? "?"} → ${app.latest_version ?? "?"})`,
      badgeClass: "bg-[#152d3a] text-[#60cdff] border-[#2a5e78]",
      Icon: ArrowUpCircle,
    },
    error: {
      label: "Ошибка проверки",
      badgeClass: "bg-[#3a1f24] text-[#ff9aa4] border-[#6b343d]",
      Icon: AlertCircle,
    },
  };

  return map[app.status];
}

function renderVersionDetails(app: AppStatusDto): string {
  const isDownloadMode = app.install_mode === "download";
  const rebootSuffix = app.reboot_required ? " · Требуется перезагрузка" : "";

  switch (app.status) {
    case "not_installed":
      if (isDownloadMode) {
        return app.latest_version
          ? `Не найдено в Загрузках · Последняя версия: ${app.latest_version}`
          : "Не найдено в папке «Загрузки»";
      }
      return app.latest_version
        ? `Не найдено в реестре · Последняя версия: ${app.latest_version}`
        : "Не найдено в реестре Windows";
    case "unchecked": {
      const hasUnknownWithLatest =
        app.installed_version?.trim().toLowerCase() === "неизвестно" &&
        Boolean(app.latest_version);
      if (hasUnknownWithLatest) {
        return isDownloadMode
          ? `В Загрузках: версия не определена · Последняя версия: ${app.latest_version}${rebootSuffix}`
          : `Установлена: версия не определена · Последняя версия: ${app.latest_version}${rebootSuffix}`;
      }
      return isDownloadMode
        ? `Скачано в Загрузки: ${app.installed_version ?? "неизвестно"}${rebootSuffix}`
        : `Установлена: ${app.installed_version ?? "неизвестно"}${rebootSuffix}`;
    }
    case "up_to_date":
      return isDownloadMode
        ? `Скачано в Загрузки: ${app.installed_version ?? "неизвестно"} · Последняя версия${rebootSuffix}`
        : `Установлена: ${app.installed_version ?? "неизвестно"} · Последняя версия${rebootSuffix}`;
    case "update_available":
      return isDownloadMode
        ? `В Загрузках: ${app.installed_version ?? "?"} → Новая: ${app.latest_version ?? "?"}${rebootSuffix}`
        : `Установлена: ${app.installed_version ?? "?"} → Новая: ${app.latest_version ?? "?"}${rebootSuffix}`;
    case "error":
      if (app.is_installed && app.installed_version) {
        const prefix = isDownloadMode ? "В Загрузках" : "Установлена";
        return `${prefix}: ${app.installed_version} · Ошибка проверки обновлений${rebootSuffix}`;
      }
      return "Не удалось проверить обновления";
  }
}

function formatMegabytes(bytes: number): string {
  return (bytes / (1024 * 1024)).toFixed(1);
}

function formatDownloadLabel(task: AppTaskState): string {
  const downloadedMb = formatMegabytes(task.downloadedBytes);
  const pct =
    task.percent !== null ? `${Math.round(task.percent)}% ` : "";
  if (task.totalBytes !== null && task.totalBytes > 0) {
    return `Скачивание… ${pct}(${downloadedMb} / ${formatMegabytes(task.totalBytes)} МБ)`;
  }
  return `Скачивание… (${downloadedMb} МБ)`;
}

function resolveFallbackReleaseUrl(app: AppStatusDto): string {
  const cleanHome = app.homepage_url.trim().replace(/\/+$/, "");
  if (
    cleanHome.startsWith("https://github.com/") &&
    !/\/releases$/i.test(cleanHome) &&
    !/\/releases\/tag\//i.test(cleanHome) &&
    app.latest_tag &&
    app.latest_tag.trim()
  ) {
    return `${cleanHome}/releases/tag/${encodeURIComponent(app.latest_tag.trim())}`;
  }
  return app.homepage_url;
}

export function AppCard({
  app,
  task,
  isQueueBusy,
  isCancelling,
  isExportingLog,
  isNotesOpen,
  notesState,
  translationState,
  onInstallOrUpdate,
  onCancelDownload,
  onInstallFallback,
  onUninstall,
  onOpenInFolder,
  onOpenHomepage,
  onViewLog,
  onDownloadLog,
  onToggleNotes,
  onRetryNotes,
  onToggleTranslate,
  onRetryTranslate,
  onOpenInGoogleTranslate,
}: AppCardProps) {
  const [confirmDeleteArmed, setConfirmDeleteArmed] = useState(false);
  const [panelHidden, setPanelHidden] = useState(!isNotesOpen);
  const confirmTimerRef = useRef<number | null>(null);
  const notesPanelRef = useRef<HTMLDivElement | null>(null);
  const notesPanelId = useId();

  const clearConfirmTimer = () => {
    if (confirmTimerRef.current !== null) {
      window.clearTimeout(confirmTimerRef.current);
      confirmTimerRef.current = null;
    }
  };

  useEffect(() => {
    return clearConfirmTimer;
  }, []);

  const { label, badgeClass, Icon } = getStatusBadge(app);
  const isDownloadMode = app.install_mode === "download";

  const isUninstalling = task?.stage === "uninstalling";
  const isWorking =
    task?.stage === "queued" ||
    task?.stage === "downloading" ||
    task?.stage === "installing" ||
    isUninstalling;

  useEffect(() => {
    if (isWorking || !app.is_installed) {
      clearConfirmTimer();
      setConfirmDeleteArmed(false);
    }
  }, [isWorking, app.is_installed]);

  const showNotesToggle = app.status === "update_available";
  const effectiveNotesOpen = showNotesToggle && isNotesOpen;

  useEffect(() => {
    const panel = notesPanelRef.current;
    if (effectiveNotesOpen) {
      setPanelHidden(false);
      return;
    }
    if (!panel) {
      setPanelHidden(true);
      return;
    }

    const reducedMotion =
      typeof window !== "undefined" &&
      window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    if (reducedMotion) {
      setPanelHidden(true);
      return;
    }

    const transitions =
      typeof panel.getAnimations === "function"
        ? panel.getAnimations().filter((anim) => anim instanceof CSSTransition)
        : [];
    if (transitions.length === 0) {
      setPanelHidden(true);
      return;
    }

    let cancelled = false;
    void Promise.allSettled(transitions.map((t) => t.finished)).then(() => {
      if (!cancelled) {
        setPanelHidden(true);
      }
    });

    return () => {
      cancelled = true;
    };
  }, [effectiveNotesOpen]);

  const hasUnknownVersionWithLatest =
    app.is_installed &&
    app.status === "unchecked" &&
    app.installed_version?.trim().toLowerCase() === "неизвестно" &&
    Boolean(app.latest_version);
  const canInstall = !isWorking && !app.is_installed;
  const canUpdate =
    !isWorking &&
    (app.status === "update_available" || hasUnknownVersionWithLatest);
  const canOpenFolder =
    !isWorking && isDownloadMode && Boolean(app.download_file_path);

  const showUninstall =
    isUninstalling || (app.is_installed && app.can_uninstall);
  const uninstallDisabled = isWorking || isQueueBusy;

  const primaryActionText = canUpdate
    ? "Обновить"
    : isDownloadMode
      ? "Скачать"
      : "Установить";

  const uninstallStatusText =
    task?.statusMessage ??
    (app.is_interactive_installer ? "Открыт мастер удаления…" : "Удаление…");

  const handleUninstallClick = () => {
    if (uninstallDisabled) {
      return;
    }
    if (!confirmDeleteArmed) {
      clearConfirmTimer();
      setConfirmDeleteArmed(true);
      confirmTimerRef.current = window.setTimeout(() => {
        confirmTimerRef.current = null;
        setConfirmDeleteArmed(false);
      }, UNINSTALL_CONFIRM_TIMEOUT_MS);
      return;
    }

    clearConfirmTimer();
    setConfirmDeleteArmed(false);
    onUninstall(app.id);
  };

  const progressStageLabel =
    task?.stage === "downloading"
      ? formatDownloadLabel(task)
      : task?.stage === "uninstalling"
        ? uninstallStatusText
        : app.is_interactive_installer
          ? "Открыт мастер установки…"
          : "Установка…";

  const cardErrorMessage =
    task?.stage === "failed" && task.errorMessage
      ? task.errorMessage
      : app.status === "error"
        ? app.error_message
        : null;

  const fallbackTag = task?.stage === "failed" ? task.fallbackTag : null;
  const fallbackVersion = task?.stage === "failed" ? task.fallbackVersion : null;
  const hasFallbackOffer = Boolean(fallbackTag && fallbackVersion);

  const fallbackActionLabel = fallbackVersion
    ? isDownloadMode
      ? `Скачать ${fallbackVersion}`
      : !app.is_installed
        ? `Установить ${fallbackVersion}`
        : `Обновить до ${fallbackVersion}`
    : "";

  return (
    <li className="win-card flex flex-col gap-3 rounded-lg border border-[#383838] bg-[#252525] px-4 py-3.5 transition-colors hover:bg-[#2a2a2a]">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div className="min-w-0 flex-1 space-y-1">
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
            <h2 className="text-[15px] font-medium text-[#f3f3f3]">
              {app.name}
            </h2>
            <span className="rounded border border-[#3d3d3d] bg-[#1e1e1e] px-1.5 py-0.5 text-[11px] font-medium text-[#b5b5b5]">
              {app.category}
            </span>

            <button
              type="button"
              onClick={() => onOpenHomepage(app.homepage_url)}
              aria-label={`${app.source_label} — открыть страницу ${app.name} в браузере`}
              className="inline-flex min-h-6 cursor-pointer items-center gap-1 rounded px-1 py-0.5 text-xs text-[#9c9c9c] transition-colors hover:bg-[#2f2f2f] hover:text-[#60cdff] hover:underline"
            >
              <span>{app.source_label}</span>
              <ExternalLink className="h-3 w-3 shrink-0" aria-hidden="true" />
            </button>

            {showUninstall && (
              <button
                type="button"
                onClick={handleUninstallClick}
                aria-disabled={uninstallDisabled}
                aria-busy={isUninstalling}
                aria-label={
                  isUninstalling
                    ? `${uninstallStatusText} ${app.name}`
                    : confirmDeleteArmed
                      ? `Точно? Подтвердить удаление ${app.name}`
                      : `Удалить ${app.name}`
                }
                className={`win-btn inline-flex min-h-6 items-center gap-1 rounded border px-2 py-0.5 text-[11px] font-medium transition-colors ${
                  isUninstalling
                    ? "cursor-default border-[#5a353c] bg-[#2f1d21] text-[#d69ba2]"
                    : confirmDeleteArmed
                      ? "cursor-pointer border-[#a84250] bg-[#66232c] text-[#ffe3e6] hover:bg-[#7d2a35]"
                      : uninstallDisabled
                        ? "cursor-default border-[#383838] bg-[#262626] text-[#757575]"
                        : "cursor-pointer border-[#434343] bg-[#2a2a2a] text-[#b8b8b8] hover:border-[#6b343d] hover:bg-[#3a1f24] hover:text-[#ffb3ba]"
                }`}
              >
                <Trash2 className="h-3 w-3 shrink-0" aria-hidden="true" />
                <span>
                  {isUninstalling
                    ? uninstallStatusText
                    : confirmDeleteArmed
                      ? "Точно?"
                      : "Удалить"}
                </span>
              </button>
            )}
          </div>

          <p className="text-xs leading-relaxed break-words text-[#b0b0b0]">
            {app.description}
          </p>

          <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1">
            <p className="text-xs leading-relaxed break-words text-[#cfcfcf] tabular-nums">
              {renderVersionDetails(app)}
            </p>

            {showNotesToggle && (
              <button
                type="button"
                aria-expanded={effectiveNotesOpen}
                aria-controls={notesPanelId}
                onClick={() => onToggleNotes(app)}
                className={`win-btn inline-flex min-h-6 cursor-pointer items-center gap-1 rounded border px-2 py-0.5 text-[11px] font-medium transition-colors ${
                  effectiveNotesOpen
                    ? "border-[#2a5e78] bg-[#152d3a] text-[#60cdff]"
                    : "border-[#3f3f3f] bg-[#2a2a2a] text-[#cfcfcf] hover:border-[#4e4e4e] hover:bg-[#323232] hover:text-[#f3f3f3]"
                }`}
              >
                <ChevronDown
                  className={`h-3.5 w-3.5 shrink-0 transition-transform duration-200 motion-reduce:transition-none ${
                    effectiveNotesOpen ? "rotate-180" : ""
                  }`}
                  aria-hidden="true"
                />
                <span>Что нового</span>
              </button>
            )}
          </div>
        </div>

        <div className="flex max-w-full flex-wrap items-center gap-2 sm:max-w-[48%] sm:flex-col sm:items-end">
          <span
            className={`win-badge inline-flex max-w-full items-center gap-1.5 rounded-md border px-2.5 py-1 text-xs font-medium break-words tabular-nums ${badgeClass}`}
          >
            <Icon className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
            <span className="min-w-0 break-words">{label}</span>
          </span>

          {(canInstall || canUpdate || canOpenFolder) && (
            <div className="flex flex-wrap items-center justify-end gap-1.5">
              {canOpenFolder && (
                <button
                  type="button"
                  onClick={() => onOpenInFolder(app.id)}
                  aria-label={`Открыть в папке — ${app.name}`}
                  className="win-btn inline-flex min-h-8 cursor-pointer items-center gap-1.5 rounded-md border border-[#474747] bg-[#2d2d2d] px-3 py-1 text-xs font-medium text-[#e8e8e8] transition-colors hover:bg-[#383838]"
                >
                  <FolderOpen className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                  <span>Открыть в папке</span>
                </button>
              )}

              {(canInstall || canUpdate) && (
                <button
                  type="button"
                  onClick={() => onInstallOrUpdate(app.id)}
                  aria-label={`${primaryActionText} ${app.name}`}
                  className={`win-btn inline-flex min-h-8 cursor-pointer items-center gap-1.5 rounded-md px-3 py-1 text-xs font-medium transition-colors ${
                    canUpdate
                      ? "bg-[#60cdff] text-[#001f2b] hover:bg-[#77d4ff] active:bg-[#4cbbe8]"
                      : "border border-[#474747] bg-[#303030] text-[#f0f0f0] hover:bg-[#3a3a3a]"
                  }`}
                >
                  {canUpdate ? (
                    <ArrowDownToLine className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                  ) : (
                    <Download className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                  )}
                  <span>{primaryActionText}</span>
                </button>
              )}
            </div>
          )}
        </div>
      </div>

      {showNotesToggle && (
        <div
          id={notesPanelId}
          ref={notesPanelRef}
          data-open={effectiveNotesOpen ? "true" : "false"}
          hidden={panelHidden}
          className="win-disclosure"
        >
          <div className="border-t border-[#323232] pt-2.5">
            <div className="rounded-md border border-[#323232] bg-[#1e1e1e] p-3">
              {notesState?.status === "error" ? (
                <div
                  role="alert"
                  className="flex flex-col gap-2 text-xs break-words text-[#ffb3ba]"
                >
                  <div className="flex items-start gap-2">
                    <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                    <span className="min-w-0 break-words">
                      {notesState.errorMessage ?? "Не удалось загрузить список изменений"}
                    </span>
                  </div>
                  <div className="flex flex-wrap items-center gap-2 pl-5">
                    <button
                      type="button"
                      onClick={() => onRetryNotes(app)}
                      className="win-btn inline-flex min-h-6 cursor-pointer items-center gap-1 rounded border border-[#8a4550] bg-[#4c262d] px-2.5 py-0.5 text-[11px] font-medium text-[#ffd4d8] transition-colors hover:bg-[#5c2e37]"
                    >
                      <RotateCcw className="h-3 w-3 shrink-0" aria-hidden="true" />
                      <span>Повторить</span>
                    </button>
                    <button
                      type="button"
                      onClick={() => onOpenHomepage(resolveFallbackReleaseUrl(app))}
                      className="win-btn inline-flex min-h-6 cursor-pointer items-center gap-1 rounded border border-[#454545] bg-[#2a2a2a] px-2.5 py-0.5 text-[11px] font-medium text-[#e6e6e6] transition-colors hover:bg-[#343434]"
                    >
                      <span>Открыть релиз</span>
                      <ExternalLink className="h-3 w-3 shrink-0" aria-hidden="true" />
                    </button>
                  </div>
                </div>
              ) : notesState?.status === "loaded" && notesState.data ? (
                notesState.data.is_empty ? (
                  <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-[#b5b5b5]">
                    <span>Автор не указал список изменений для этой версии</span>
                    <button
                      type="button"
                      onClick={() =>
                        onOpenHomepage(
                          notesState.data?.release_url || resolveFallbackReleaseUrl(app)
                        )
                      }
                      className="win-btn inline-flex min-h-6 shrink-0 cursor-pointer items-center gap-1 rounded border border-[#454545] bg-[#2a2a2a] px-2.5 py-0.5 text-[11px] font-medium text-[#e6e6e6] transition-colors hover:border-[#2a5e78] hover:text-[#60cdff]"
                    >
                      <span>Открыть релиз в браузере</span>
                      <ExternalLink className="h-3 w-3 shrink-0" aria-hidden="true" />
                    </button>
                  </div>
                ) : (
                  (() => {
                    const sourceMarkdown = notesState.data.body_markdown;
                    const showTranslateBtn = shouldShowTranslateButton(sourceMarkdown);
                    const isTranslating = translationState?.status === "loading";
                    const isShowingTranslated =
                      translationState?.status === "translated" &&
                      translationState.showTranslated &&
                      Boolean(translationState.translatedText);
                    const displayedMarkdown = isShowingTranslated
                      ? (translationState.translatedText ?? sourceMarkdown)
                      : sourceMarkdown;

                    return (
                      <div className="space-y-2.5">
                        {showTranslateBtn && (
                          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[#2c2c2c] pb-2">
                            <span className="text-[11px] font-medium text-[#9c9c9c]">
                              {isShowingTranslated ? "Перевод списка изменений" : "Список изменений"}
                            </span>
                            <button
                              type="button"
                              aria-disabled={isTranslating}
                              aria-busy={isTranslating}
                              onClick={() => {
                                if (!isTranslating) {
                                  onToggleTranslate(app, sourceMarkdown);
                                }
                              }}
                              className={`win-btn inline-flex min-h-6 shrink-0 items-center gap-1 rounded border px-2 py-0.5 text-[11px] font-medium transition-colors ${
                                isTranslating
                                  ? "cursor-default border-[#3a3a3a] bg-[#262626] text-[#909090]"
                                  : isShowingTranslated
                                    ? "cursor-pointer border-[#2a5e78] bg-[#152d3a] text-[#60cdff] hover:bg-[#1c3949]"
                                    : "cursor-pointer border-[#454545] bg-[#2a2a2a] text-[#e6e6e6] hover:border-[#2a5e78] hover:text-[#60cdff]"
                              }`}
                            >
                              {isTranslating ? (
                                <Loader2
                                  className="h-3 w-3 shrink-0 animate-spin motion-reduce:animate-none"
                                  aria-hidden="true"
                                />
                              ) : (
                                <Languages className="h-3 w-3 shrink-0" aria-hidden="true" />
                              )}
                              <span>
                                {isTranslating
                                  ? "Перевод…"
                                  : isShowingTranslated
                                    ? "Показать оригинал"
                                    : "Перевести"}
                              </span>
                            </button>
                          </div>
                        )}

                        {isShowingTranslated && (
                          <p className="flex items-start gap-1.5 rounded border border-[#323232] bg-[#242424] px-2 py-1.5 text-[11px] leading-snug text-[#9c9c9c]">
                            <Info className="mt-0.5 h-3 w-3 shrink-0 text-[#8a8a8a]" aria-hidden="true" />
                            <span>
                              Автоперевод (Google Переводчик) — технические термины и отдельные фразы могут быть переведены неточно.
                            </span>
                          </p>
                        )}

                        {translationState?.status === "error" && (
                          <div
                            role="status"
                            className="flex flex-wrap items-center justify-between gap-2 rounded border border-[#614a22] bg-[#2e2416] px-2.5 py-1.5 text-[11px] text-[#f0d399]"
                          >
                            <div className="min-w-0 space-y-0.5">
                              <p>Не удалось перевести автоматически</p>
                              {translationState.errorMessage && (
                                <p className="text-[10px] leading-snug break-words text-[#d9bc82]">
                                  {translationState.errorMessage}
                                </p>
                              )}
                            </div>
                            <div className="flex flex-wrap items-center gap-1.5">
                              <button
                                type="button"
                                onClick={() => onOpenInGoogleTranslate(sourceMarkdown)}
                                className="win-btn inline-flex min-h-6 cursor-pointer items-center gap-1 rounded border border-[#785c2a] bg-[#3d301d] px-2 py-0.5 text-[11px] font-medium text-[#ffe6b3] transition-colors hover:bg-[#4a3a23]"
                              >
                                <span>Открыть в Google Переводчике</span>
                                <ExternalLink className="h-3 w-3 shrink-0" aria-hidden="true" />
                              </button>
                              <button
                                type="button"
                                onClick={() => onRetryTranslate(app, sourceMarkdown)}
                                className="win-btn inline-flex min-h-6 cursor-pointer items-center gap-1 rounded border border-[#454545] bg-[#2a2a2a] px-2 py-0.5 text-[11px] font-medium text-[#e6e6e6] transition-colors hover:bg-[#343434]"
                              >
                                <RotateCcw className="h-3 w-3 shrink-0" aria-hidden="true" />
                                <span>Повторить</span>
                              </button>
                            </div>
                          </div>
                        )}

                        <div className="max-h-60 overflow-y-auto pr-1.5">
                          <MarkdownNotes
                            markdown={displayedMarkdown}
                            onOpenExternalUrl={onOpenHomepage}
                          />
                        </div>
                        <div className="flex items-center justify-between border-t border-[#2c2c2c] pt-2 text-[11px] text-[#9c9c9c]">
                          <span className="tabular-nums">
                            Версия {notesState.data.version || app.latest_version || ""}
                          </span>
                          <button
                            type="button"
                            onClick={() =>
                              onOpenHomepage(
                                notesState.data?.release_url || resolveFallbackReleaseUrl(app)
                              )
                            }
                            className="inline-flex cursor-pointer items-center gap-1 text-[#9c9c9c] transition-colors hover:text-[#60cdff] hover:underline"
                          >
                            <span>Открыть релиз в браузере</span>
                            <ExternalLink className="h-3 w-3 shrink-0" aria-hidden="true" />
                          </button>
                        </div>
                      </div>
                    );
                  })()
                )
              ) : (
                <div
                  aria-busy="true"
                  className="flex items-center gap-2 py-1 text-xs text-[#b5b5b5]"
                >
                  <Loader2
                    className="h-3.5 w-3.5 shrink-0 animate-spin text-[#60cdff] motion-reduce:animate-none"
                    aria-hidden="true"
                  />
                  <span>Загрузка списка изменений…</span>
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {task?.stage === "queued" && (
        <div className="flex items-center gap-2 border-t border-[#323232] pt-2.5 text-xs text-[#b5b5b5]">
          <Clock className="h-3.5 w-3.5 shrink-0 text-[#9c9c9c]" aria-hidden="true" />
          <span>
            {isDownloadMode
              ? "В очереди на скачивание…"
              : "В очереди на установку…"}
          </span>
        </div>
      )}

      {(task?.stage === "downloading" ||
        task?.stage === "installing" ||
        task?.stage === "uninstalling") && (
        <div className="space-y-1.5 border-t border-[#323232] pt-2.5">
          <div className="flex items-center justify-between gap-2 text-xs text-[#d6d6d6] tabular-nums">
            <span>{progressStageLabel}</span>
            {task.stage === "downloading" && (
              <button
                type="button"
                onClick={() => {
                  if (!isCancelling) {
                    onCancelDownload(app.id);
                  }
                }}
                aria-disabled={isCancelling}
                aria-label={`Отменить скачивание ${app.name}`}
                className={`win-btn inline-flex min-h-6 shrink-0 items-center rounded border px-2 py-0.5 text-[11px] font-medium transition-colors ${
                  isCancelling
                    ? "cursor-default border-[#3a3a3a] bg-[#262626] text-[#808080]"
                    : "cursor-pointer border-[#474747] bg-[#2e2e2e] text-[#e8e8e8] hover:border-[#5a5a5a] hover:bg-[#383838]"
                }`}
              >
                {isCancelling ? "Отмена…" : "Отменить"}
              </button>
            )}
          </div>

          {task.stage === "downloading" && task.percent !== null ? (
            <progress
              className="win-progress block h-1.5 w-full"
              max={100}
              value={task.percent}
              aria-label={`Прогресс скачивания ${app.name}`}
            />
          ) : (
            <progress
              className="win-progress block h-1.5 w-full"
              aria-label={`${progressStageLabel} ${app.name}`}
            />
          )}
        </div>
      )}

      {cardErrorMessage && (
        <div
          role="alert"
          className="flex flex-col gap-2 rounded-md border border-[#6b343d] bg-[#3a1f24] px-3 py-2 text-xs break-words text-[#ffb3ba]"
        >
          <div className="flex items-start gap-2">
            <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" aria-hidden="true" />
            <span className="min-w-0 break-words">{cardErrorMessage}</span>
          </div>

          {hasFallbackOffer && fallbackTag && fallbackVersion && (
            <div className="flex flex-wrap items-center justify-between gap-2 rounded border border-[#2a5e78]/80 bg-[#152d3a]/80 px-2.5 py-1.5 text-[11px] text-[#d6efff]">
              <span>
                Доступна предыдущая стабильная версия{" "}
                <strong className="font-semibold text-[#ffffff] tabular-nums">
                  {fallbackVersion}
                </strong>
              </span>
              <button
                type="button"
                onClick={() => {
                  if (!isQueueBusy) {
                    onInstallFallback(app.id, fallbackTag);
                  }
                }}
                aria-disabled={isQueueBusy}
                className={`win-btn inline-flex min-h-6 shrink-0 items-center gap-1 rounded px-2.5 py-0.5 text-[11px] font-medium transition-colors ${
                  isQueueBusy
                    ? "cursor-default bg-[#2d4a57] text-[#a9cfe0]"
                    : "cursor-pointer bg-[#60cdff] text-[#001f2b] hover:bg-[#77d4ff] active:bg-[#4cbbe8]"
                }`}
              >
                {isDownloadMode || !app.is_installed ? (
                  <Download className="h-3 w-3 shrink-0" aria-hidden="true" />
                ) : (
                  <ArrowDownToLine className="h-3 w-3 shrink-0" aria-hidden="true" />
                )}
                <span>{fallbackActionLabel}</span>
              </button>
            </div>
          )}

          <div className="flex flex-wrap items-center gap-1.5 pl-5">
            <button
              type="button"
              onClick={() => onViewLog(cardErrorMessage)}
              className="win-btn inline-flex min-h-6 cursor-pointer items-center gap-1 rounded border border-[#8a4550] bg-[#4c262d] px-2 py-0.5 text-[11px] font-medium text-[#ffd4d8] transition-colors hover:bg-[#5c2e37]"
            >
              <FileText className="h-3 w-3 shrink-0" aria-hidden="true" />
              <span>Посмотреть лог</span>
            </button>

            <button
              type="button"
              onClick={() => onDownloadLog(cardErrorMessage)}
              aria-disabled={isExportingLog}
              className={`win-btn inline-flex min-h-6 items-center gap-1 rounded border border-[#8a4550] bg-[#4c262d] px-2 py-0.5 text-[11px] font-medium text-[#ffd4d8] transition-colors ${
                isExportingLog
                  ? "cursor-default opacity-60"
                  : "cursor-pointer hover:bg-[#5c2e37]"
              }`}
            >
              <Download className="h-3 w-3 shrink-0" aria-hidden="true" />
              <span>Скачать лог</span>
            </button>
          </div>
        </div>
      )}
    </li>
  );
}
