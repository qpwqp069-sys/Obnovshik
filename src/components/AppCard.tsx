import {
  AlertCircle,
  ArrowDownToLine,
  ArrowUpCircle,
  CheckCircle2,
  CircleSlash,
  Clock,
  Download,
  ExternalLink,
  FileText,
  FolderOpen,
  HardDrive,
  Trash2,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { AppStatusDto, AppTaskState, UpdateStatus } from "../types/app";

interface AppCardProps {
  app: AppStatusDto;
  task?: AppTaskState;
  isQueueBusy: boolean;
  isExportingLog: boolean;
  onInstallOrUpdate: (appId: string) => void;
  onUninstall: (appId: string) => void;
  onOpenInFolder: (appId: string) => void;
  onOpenHomepage: (url: string) => void;
  onViewLog: (errorMessage: string) => void;
  onDownloadLog: (errorMessage: string) => void;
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
    case "unchecked":
      return isDownloadMode
        ? `Скачано в Загрузки: ${app.installed_version ?? "неизвестно"}`
        : `Установлена: ${app.installed_version ?? "неизвестно"}`;
    case "up_to_date":
      return isDownloadMode
        ? `Скачано в Загрузки: ${app.installed_version ?? "неизвестно"} · Последняя версия`
        : `Установлена: ${app.installed_version ?? "неизвестно"} · Последняя версия`;
    case "update_available":
      return isDownloadMode
        ? `В Загрузках: ${app.installed_version ?? "?"} → Новая: ${app.latest_version ?? "?"}`
        : `Установлена: ${app.installed_version ?? "?"} → Новая: ${app.latest_version ?? "?"}`;
    case "error":
      if (app.installed_version) {
        const prefix = isDownloadMode ? "В Загрузках" : "Установлена";
        return `${prefix}: ${app.installed_version} · Ошибка проверки обновлений`;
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

export function AppCard({
  app,
  task,
  isQueueBusy,
  isExportingLog,
  onInstallOrUpdate,
  onUninstall,
  onOpenInFolder,
  onOpenHomepage,
  onViewLog,
  onDownloadLog,
}: AppCardProps) {
  const [confirmDeleteArmed, setConfirmDeleteArmed] = useState(false);
  const confirmTimerRef = useRef<number | null>(null);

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
    if (isWorking || app.status === "not_installed") {
      clearConfirmTimer();
      setConfirmDeleteArmed(false);
    }
  }, [isWorking, app.status]);

  const canInstall = !isWorking && app.status === "not_installed";
  const canUpdate = !isWorking && app.status === "update_available";
  const canOpenFolder =
    !isWorking && isDownloadMode && Boolean(app.download_file_path);

  const showUninstall =
    isUninstalling || (app.status !== "not_installed" && app.can_uninstall);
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

  return (
    <li className="win-card flex flex-col gap-3 rounded-lg border border-[#383838] bg-[#252525] px-4 py-3.5 transition-colors hover:bg-[#2a2a2a]">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div className="min-w-0 space-y-1">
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

          <p className="text-xs leading-relaxed break-words text-[#cfcfcf] tabular-nums">
            {renderVersionDetails(app)}
          </p>
        </div>

        <div className="flex shrink-0 flex-wrap items-center gap-2 sm:flex-col sm:items-end">
          <span
            className={`win-badge inline-flex items-center gap-1.5 rounded-md border px-2.5 py-1 text-xs font-medium tabular-nums ${badgeClass}`}
          >
            <Icon className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
            <span>{label}</span>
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
