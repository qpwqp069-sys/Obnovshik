import {
  AlertCircle,
  CheckCircle2,
  Download,
  ExternalLink,
  Gift,
  Info,
  Loader2,
  RefreshCw,
  Settings,
  X,
} from "lucide-react";
import { useEffect, useId, useRef, useState } from "react";
import type {
  AppSettings,
  CloseBehavior,
  PromoRedeemStatus,
  SelfUpdateCheckDto,
  SelfUpdateTaskState,
  TrayCompletionBehavior,
} from "../types/app";
import { MarkdownNotes } from "./MarkdownNotes";

interface SettingsModalProps {
  isOpen: boolean;
  appVersion: string;
  settings: AppSettings;
  isSavingSettings: boolean;
  settingsError: string | null;
  selfUpdateInfo: SelfUpdateCheckDto | null;
  isCheckingSelfUpdate: boolean;
  selfUpdateError: string | null;
  selfUpdateTask: SelfUpdateTaskState | null;
  isCancellingSelfUpdate: boolean;
  isSubmittingPromo: boolean;
  promoStatus: PromoRedeemStatus | null;
  promoMessage: string | null;
  onUpdateSettings: (next: AppSettings) => void;
  onCheckSelfUpdate: () => void;
  onStartSelfUpdate: () => void;
  onCancelSelfUpdate: () => void;
  onRedeemPromo: (code: string) => void;
  onResetPromoFeedback: () => void;
  onOpenExternalUrl: (url: string) => void;
  onClose: () => void;
}

function formatMegabytes(bytes: number): string {
  return (bytes / (1024 * 1024)).toFixed(1);
}

function formatSelfUpdateProgress(task: SelfUpdateTaskState): string {
  if (task.stage === "launching") {
    return task.message ?? "Запуск установщика…";
  }
  const downloadedMb = formatMegabytes(task.downloadedBytes);
  const pct = task.percent !== null ? `${Math.round(task.percent)}% ` : "";
  if (task.totalBytes !== null && task.totalBytes > 0) {
    return `Скачивание… ${pct}(${downloadedMb} / ${formatMegabytes(task.totalBytes)} МБ)`;
  }
  return task.message ?? `Скачивание… (${downloadedMb} МБ)`;
}

export function SettingsModal({
  isOpen,
  appVersion,
  settings,
  isSavingSettings,
  settingsError,
  selfUpdateInfo,
  isCheckingSelfUpdate,
  selfUpdateError,
  selfUpdateTask,
  isCancellingSelfUpdate,
  isSubmittingPromo,
  promoStatus,
  promoMessage,
  onUpdateSettings,
  onCheckSelfUpdate,
  onStartSelfUpdate,
  onCancelSelfUpdate,
  onRedeemPromo,
  onResetPromoFeedback,
  onOpenExternalUrl,
  onClose,
}: SettingsModalProps) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const pressedOutsideRef = useRef(false);
  const [promoInput, setPromoInput] = useState("");
  const promoHeadingId = useId();
  const promoInputId = useId();
  const promoStatusId = useId();

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) {
      return;
    }

    if (isOpen && !dialog.open) {
      dialog.returnValue = "";
      setPromoInput("");
      dialog.showModal();
    } else if (!isOpen && dialog.open) {
      dialog.close();
    }
  }, [isOpen]);

  const handleClose = () => {
    const dialog = dialogRef.current;
    if (dialog) {
      dialog.returnValue = "";
    }
    onClose();
  };

  const isPointerOutsideDialog = (
    event: React.PointerEvent<HTMLDialogElement>,
    dialog: HTMLDialogElement
  ): boolean => {
    const rect = dialog.getBoundingClientRect();
    return (
      event.clientX < rect.left ||
      event.clientX > rect.right ||
      event.clientY < rect.top ||
      event.clientY > rect.bottom
    );
  };

  const handlePointerDown = (event: React.PointerEvent<HTMLDialogElement>) => {
    const dialog = dialogRef.current;
    if (!dialog || "closedBy" in HTMLDialogElement.prototype) {
      pressedOutsideRef.current = false;
      return;
    }
    pressedOutsideRef.current = isPointerOutsideDialog(event, dialog);
  };

  const handlePointerUp = (event: React.PointerEvent<HTMLDialogElement>) => {
    const dialog = dialogRef.current;
    const wasPressedOutside = pressedOutsideRef.current;
    pressedOutsideRef.current = false;
    if (!dialog || "closedBy" in HTMLDialogElement.prototype) {
      return;
    }
    if (wasPressedOutside && isPointerOutsideDialog(event, dialog)) {
      dialog.close();
    }
  };

  const isDownloadingSelfUpdate = selfUpdateTask?.stage === "downloading";
  const isLaunchingSelfUpdate = selfUpdateTask?.stage === "launching";
  const isSelfUpdateBusy = isDownloadingSelfUpdate || isLaunchingSelfUpdate;
  const checkButtonDisabled = isCheckingSelfUpdate || isSelfUpdateBusy;

  const displayVersion = selfUpdateInfo?.current_version || appVersion;
  const latestVer = selfUpdateInfo?.latest_version ?? selfUpdateInfo?.latest_tag ?? "";

  const handleCloseBehaviorChange = (value: CloseBehavior) => {
    if (settings.close_behavior === value || isSavingSettings) {
      return;
    }
    onUpdateSettings({ ...settings, close_behavior: value });
  };

  const handleTrayCompletionChange = (value: TrayCompletionBehavior) => {
    if (settings.tray_completion_behavior === value || isSavingSettings) {
      return;
    }
    onUpdateSettings({ ...settings, tray_completion_behavior: value });
  };

  const handlePromoSubmit = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (isSubmittingPromo) {
      return;
    }
    onRedeemPromo(promoInput);
  };

  return (
    <dialog
      ref={dialogRef}
      {...({ closedby: "any" } as Record<string, string>)}
      aria-labelledby="settings-modal-title"
      onClose={handleClose}
      onPointerDown={handlePointerDown}
      onPointerUp={handlePointerUp}
      className="win-dialog m-auto w-[min(94vw,560px)] rounded-xl border border-[#424242] bg-[#252525] p-0 text-[#f3f3f3] shadow-2xl"
    >
      <div className="flex max-h-[86vh] flex-col">
        <div className="flex items-center justify-between gap-3 border-b border-[#343434] px-5 py-3.5">
          <div className="flex min-w-0 items-center gap-2.5">
            <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border border-[#3d3d3d] bg-[#1e1e1e] text-[#60cdff]">
              <Settings className="h-4 w-4" aria-hidden="true" />
            </div>
            <div className="min-w-0">
              <h1
                id="settings-modal-title"
                className="truncate text-base font-semibold text-[#f5f5f5]"
              >
                Настройки
              </h1>
              <p className="truncate text-xs text-[#9c9c9c] tabular-nums">
                Обновщик v{displayVersion}
              </p>
            </div>
          </div>

          <button
            type="button"
            onClick={() => dialogRef.current?.close()}
            aria-label="Закрыть окно настроек"
            className="win-btn flex h-8 w-8 shrink-0 cursor-pointer items-center justify-center rounded-md text-[#b0b0b0] transition-colors hover:bg-[#333333] hover:text-[#f5f5f5]"
          >
            <X className="h-4 w-4" aria-hidden="true" />
          </button>
        </div>

        <div className="min-h-0 flex-1 space-y-4 overflow-y-auto p-5">
          {settingsError && (
            <div
              role="alert"
              className="flex items-start gap-2 rounded-lg border border-[#6b343d] bg-[#3a1f24] px-3 py-2 text-xs break-words text-[#ffb3ba]"
            >
              <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" aria-hidden="true" />
              <span>{settingsError}</span>
            </div>
          )}

          <section className="space-y-3 rounded-lg border border-[#343434] bg-[#1e1e1e] p-4">
            <h2 className="text-sm font-semibold text-[#f3f3f3]">
              Обновление Обновщика
            </h2>

            <label className="flex cursor-pointer items-center gap-2.5 text-xs text-[#e2e2e2] select-none">
              <input
                type="checkbox"
                checked={settings.auto_check_updates}
                disabled={isSavingSettings}
                onChange={(e) =>
                  onUpdateSettings({
                    ...settings,
                    auto_check_updates: e.target.checked,
                  })
                }
                className="h-4 w-4 shrink-0 cursor-pointer rounded"
              />
              <span>Проверять обновления при запуске</span>
            </label>

            <div className="flex flex-wrap items-center gap-2.5 pt-0.5">
              <button
                type="button"
                onClick={onCheckSelfUpdate}
                aria-disabled={checkButtonDisabled}
                aria-busy={isCheckingSelfUpdate}
                className={`win-btn inline-flex min-h-8 items-center justify-center gap-1.5 rounded-md border px-3 py-1.5 text-xs font-medium transition-colors ${
                  checkButtonDisabled
                    ? "cursor-default border-[#333333] bg-[#242424] text-[#757575]"
                    : "cursor-pointer border-[#474747] bg-[#2e2e2e] text-[#f0f0f0] hover:bg-[#383838]"
                }`}
              >
                <RefreshCw
                  className={`h-3.5 w-3.5 shrink-0 ${
                    isCheckingSelfUpdate ? "animate-spin motion-reduce:animate-none" : ""
                  }`}
                  aria-hidden="true"
                />
                <span>
                  {isCheckingSelfUpdate ? "Проверка…" : "Проверить обновления"}
                </span>
              </button>

              {!isCheckingSelfUpdate &&
                !selfUpdateError &&
                selfUpdateInfo &&
                !selfUpdateInfo.has_update && (
                  <p className="inline-flex items-center gap-1.5 text-xs text-[#7ae0a8] tabular-nums">
                    <CheckCircle2 className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                    <span>У вас актуальная версия (v{selfUpdateInfo.current_version})</span>
                  </p>
                )}
            </div>

            {selfUpdateError && (
              <div
                role="alert"
                className="flex items-start gap-2 rounded-md border border-[#6b343d] bg-[#3a1f24] px-3 py-2 text-xs break-words text-[#ffb3ba]"
              >
                <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                <span>{selfUpdateError}</span>
              </div>
            )}

            {selfUpdateInfo?.has_update && (
              <div className="space-y-3 border-t border-[#2d2d2d] pt-3">
                {isSelfUpdateBusy && selfUpdateTask ? (
                  <div className="space-y-1.5">
                    <div className="flex items-center justify-between gap-2 text-xs text-[#d6d6d6] tabular-nums">
                      <span>{formatSelfUpdateProgress(selfUpdateTask)}</span>
                      {isDownloadingSelfUpdate && (
                        <button
                          type="button"
                          onClick={onCancelSelfUpdate}
                          aria-disabled={isCancellingSelfUpdate}
                          className={`win-btn inline-flex min-h-6 shrink-0 items-center rounded border px-2 py-0.5 text-[11px] font-medium transition-colors ${
                            isCancellingSelfUpdate
                              ? "cursor-default border-[#3a3a3a] bg-[#262626] text-[#808080]"
                              : "cursor-pointer border-[#474747] bg-[#2e2e2e] text-[#e8e8e8] hover:border-[#5a5a5a] hover:bg-[#383838]"
                          }`}
                        >
                          {isCancellingSelfUpdate ? "Отмена…" : "Отменить"}
                        </button>
                      )}
                    </div>
                    {isDownloadingSelfUpdate && selfUpdateTask.percent !== null ? (
                      <progress
                        className="win-progress block h-1.5 w-full"
                        max={100}
                        value={selfUpdateTask.percent}
                        aria-label="Прогресс скачивания обновления Обновщика"
                      />
                    ) : (
                      <progress
                        className="win-progress block h-1.5 w-full"
                        aria-label="Загрузка обновления Обновщика"
                      />
                    )}
                  </div>
                ) : selfUpdateInfo.has_installer_asset ? (
                  <div className="flex flex-wrap items-center gap-2">
                    <button
                      type="button"
                      onClick={onStartSelfUpdate}
                      className="win-btn inline-flex min-h-8 cursor-pointer items-center gap-1.5 rounded-md bg-[#60cdff] px-3.5 py-1.5 text-xs font-medium text-[#001f2b] transition-colors hover:bg-[#77d4ff] active:bg-[#4cbbe8]"
                    >
                      <Download className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                      <span>Скачать и установить v{latestVer}</span>
                    </button>
                  </div>
                ) : (
                  <div className="space-y-2 rounded-md border border-[#454545] bg-[#252525] px-3 py-2.5 text-xs text-[#cfcfcf]">
                    <p>
                      В релизе v{latestVer} на GitHub не найден установщик Setup. Вы можете открыть страницу релиза вручную.
                    </p>
                    <button
                      type="button"
                      onClick={() => onOpenExternalUrl(selfUpdateInfo.release_url)}
                      className="win-btn inline-flex min-h-7 cursor-pointer items-center gap-1.5 rounded border border-[#474747] bg-[#2e2e2e] px-2.5 py-1 text-xs font-medium text-[#f0f0f0] transition-colors hover:bg-[#383838]"
                    >
                      <span>Открыть релиз</span>
                      <ExternalLink className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                    </button>
                  </div>
                )}

                {selfUpdateTask?.stage === "failed" && selfUpdateTask.message && (
                  <div
                    role="alert"
                    className="flex flex-col gap-2 rounded-md border border-[#6b343d] bg-[#3a1f24] px-3 py-2 text-xs break-words text-[#ffb3ba]"
                  >
                    <div className="flex items-start gap-2">
                      <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                      <span>{selfUpdateTask.message}</span>
                    </div>
                    <div>
                      <button
                        type="button"
                        onClick={() => onOpenExternalUrl(selfUpdateInfo.release_url)}
                        className="win-btn inline-flex min-h-6 cursor-pointer items-center gap-1 rounded border border-[#8a4550] bg-[#4c262d] px-2.5 py-0.5 text-[11px] font-medium text-[#ffd4d8] transition-colors hover:bg-[#5c2e37]"
                      >
                        <span>Открыть релиз</span>
                        <ExternalLink className="h-3 w-3 shrink-0" aria-hidden="true" />
                      </button>
                    </div>
                  </div>
                )}

                {selfUpdateInfo.release_notes.trim() ? (
                  <div className="space-y-1.5">
                    <h3 className="text-xs font-medium text-[#cfcfcf] tabular-nums">
                      Что нового в v{latestVer}
                    </h3>
                    <div className="max-h-48 overflow-y-auto rounded-md border border-[#323232] bg-[#161616] p-3">
                      <MarkdownNotes
                        markdown={selfUpdateInfo.release_notes}
                        onOpenExternalUrl={onOpenExternalUrl}
                      />
                    </div>
                  </div>
                ) : (
                  <p className="text-xs text-[#9c9c9c]">
                    Список изменений для v{latestVer} не указан.
                  </p>
                )}
              </div>
            )}
          </section>

          <section className="space-y-3.5 rounded-lg border border-[#343434] bg-[#1e1e1e] p-4">
            <h2 className="text-sm font-semibold text-[#f3f3f3]">
              Фоновый режим и трей
            </h2>

            <fieldset className="space-y-2 border-0 p-0">
              <legend className="text-xs font-medium text-[#cfcfcf]">
                При закрытии окна (когда нет активных загрузок)
              </legend>
              <div className="space-y-1.5 pt-1">
                <label className="flex cursor-pointer items-center gap-2.5 text-xs text-[#e2e2e2] select-none">
                  <input
                    type="radio"
                    name="close-behavior"
                    value="exit"
                    checked={settings.close_behavior === "exit"}
                    disabled={isSavingSettings}
                    onChange={() => handleCloseBehaviorChange("exit")}
                    className="h-4 w-4 shrink-0 cursor-pointer"
                  />
                  <span>Закрывать программу</span>
                </label>

                <label className="flex cursor-pointer items-center gap-2.5 text-xs text-[#e2e2e2] select-none">
                  <input
                    type="radio"
                    name="close-behavior"
                    value="minimize_to_tray"
                    checked={settings.close_behavior === "minimize_to_tray"}
                    disabled={isSavingSettings}
                    onChange={() => handleCloseBehaviorChange("minimize_to_tray")}
                    className="h-4 w-4 shrink-0 cursor-pointer"
                  />
                  <span>Сворачивать в трей</span>
                </label>
              </div>
              <p className="text-[11px] leading-snug text-[#969696]">
                Если идёт скачивание или установка, нажатие × всегда сворачивает программу в трей без прерывания процесса.
              </p>
            </fieldset>

            <fieldset className="space-y-2 border-t border-[#2d2d2d] pt-3">
              <legend className="text-xs font-medium text-[#cfcfcf]">
                После завершения фоновых задач в трее
              </legend>
              <div className="space-y-1.5 pt-1">
                <label className="flex cursor-pointer items-center gap-2.5 text-xs text-[#e2e2e2] select-none">
                  <input
                    type="radio"
                    name="tray-completion-behavior"
                    value="notify_only"
                    checked={settings.tray_completion_behavior === "notify_only"}
                    disabled={isSavingSettings}
                    onChange={() => handleTrayCompletionChange("notify_only")}
                    className="h-4 w-4 shrink-0 cursor-pointer"
                  />
                  <span>Отправить уведомление Windows</span>
                </label>

                <label className="flex cursor-pointer items-center gap-2.5 text-xs text-[#e2e2e2] select-none">
                  <input
                    type="radio"
                    name="tray-completion-behavior"
                    value="notify_and_exit"
                    checked={settings.tray_completion_behavior === "notify_and_exit"}
                    disabled={isSavingSettings}
                    onChange={() => handleTrayCompletionChange("notify_and_exit")}
                    className="h-4 w-4 shrink-0 cursor-pointer"
                  />
                  <span>Отправить уведомление и автоматически закрыть программу</span>
                </label>
              </div>
            </fieldset>
          </section>

          <section className="space-y-3 rounded-lg border border-[#343434] bg-[#1e1e1e] p-4">
            <div className="flex items-center gap-2">
              <Gift className="h-4 w-4 shrink-0 text-[#60cdff]" aria-hidden="true" />
              <h2 id={promoHeadingId} className="text-sm font-semibold text-[#f3f3f3]">
                Промокод
              </h2>
            </div>

            <form
              method="POST"
              aria-labelledby={promoHeadingId}
              onSubmit={handlePromoSubmit}
              className="space-y-2.5"
            >
              <div className="space-y-1.5">
                <label
                  htmlFor={promoInputId}
                  className="block text-xs font-medium text-[#cfcfcf]"
                >
                  Введите промокод
                </label>

                <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
                  <input
                    id={promoInputId}
                    name="promo_code"
                    type="text"
                    value={promoInput}
                    onChange={(e) => {
                      setPromoInput(e.target.value);
                      if (promoStatus !== null || promoMessage !== null) {
                        onResetPromoFeedback();
                      }
                    }}
                    autoComplete="off"
                    autoCorrect="off"
                    autoCapitalize="none"
                    spellCheck={false}
                    enterKeyHint="done"
                    aria-invalid={promoStatus === "invalid" ? true : undefined}
                    aria-describedby={promoMessage ? promoStatusId : undefined}
                    className="h-9 min-w-0 flex-1 rounded-md border border-[#3f3f3f] bg-[#161616] px-3 text-sm text-[#f3f3f3] transition-colors focus:border-[#60cdff]"
                  />

                  <button
                    type="submit"
                    aria-disabled={isSubmittingPromo}
                    aria-busy={isSubmittingPromo}
                    className={`win-btn inline-flex h-9 shrink-0 items-center justify-center gap-1.5 rounded-md px-4 text-xs font-medium transition-colors ${
                      isSubmittingPromo
                        ? "cursor-default bg-[#2d4a57] text-[#a9cfe0]"
                        : "cursor-pointer bg-[#60cdff] text-[#001f2b] hover:bg-[#77d4ff] active:bg-[#4cbbe8]"
                    }`}
                  >
                    {isSubmittingPromo && (
                      <Loader2
                        className="h-3.5 w-3.5 shrink-0 animate-spin motion-reduce:animate-none"
                        aria-hidden="true"
                      />
                    )}
                    <span>{isSubmittingPromo ? "Проверка…" : "Активировать"}</span>
                  </button>
                </div>
              </div>

              {promoMessage && (
                <div
                  id={promoStatusId}
                  role="status"
                  aria-live="polite"
                  className={`flex items-start gap-2 rounded-lg border px-3 py-2 text-xs leading-relaxed break-words ${
                    promoStatus === "activated"
                      ? "border-[#2b6345] bg-[#182820] text-[#7ae0a8]"
                      : promoStatus === "already_activated"
                        ? "border-[#2a5e78] bg-[#152d3a] text-[#a9e2ff]"
                        : "border-[#6b343d] bg-[#3a1f24] text-[#ffb3ba]"
                  }`}
                >
                  {promoStatus === "activated" ? (
                    <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
                  ) : promoStatus === "already_activated" ? (
                    <Info className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
                  ) : (
                    <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
                  )}
                  <span>{promoMessage}</span>
                </div>
              )}
            </form>
          </section>
        </div>

        <div className="flex items-center justify-between gap-2 border-t border-[#343434] px-5 py-3.5">
          <div className="flex items-center gap-1.5 text-[11px] text-[#969696]">
            {isSavingSettings && (
              <>
                <Loader2
                  className="h-3 w-3 shrink-0 animate-spin motion-reduce:animate-none"
                  aria-hidden="true"
                />
                <span>Сохранение…</span>
              </>
            )}
          </div>

          <button
            type="button"
            onClick={() => dialogRef.current?.close()}
            className="win-btn min-h-8 cursor-pointer rounded-md border border-[#474747] bg-[#2e2e2e] px-3.5 py-1.5 text-xs font-medium text-[#f0f0f0] transition-colors hover:bg-[#383838]"
          >
            Закрыть
          </button>
        </div>
      </div>
    </dialog>
  );
}
