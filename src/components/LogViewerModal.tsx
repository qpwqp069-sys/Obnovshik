import { Check, Copy, Download, FileText, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";

interface LogViewerModalProps {
  isOpen: boolean;
  logContent: string;
  isLoading: boolean;
  loadError: string | null;
  contextError: string | null;
  isExporting: boolean;
  exportError: string | null;
  onDownload: () => void;
  onClose: () => void;
}

const COPY_FEEDBACK_TIMEOUT_MS = 2000;

function legacyCopyToClipboard(
  text: string,
  container?: HTMLElement | null
): boolean {
  const previousFocus = document.activeElement as HTMLElement | null;
  const field = document.createElement("textarea");
  field.value = text;
  field.setAttribute("readonly", "");
  field.style.cssText =
    "position:fixed;inset-block-start:0;inset-inline-start:0;opacity:0;pointer-events:none;";
  (container ?? document.body).append(field);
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

export function LogViewerModal({
  isOpen,
  logContent,
  isLoading,
  loadError,
  contextError,
  isExporting,
  exportError,
  onDownload,
  onClose,
}: LogViewerModalProps) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const logBoxRef = useRef<HTMLPreElement>(null);
  const pressedOutsideRef = useRef(false);
  const closingProgrammaticallyRef = useRef(false);
  const copyTimerRef = useRef<number | null>(null);

  const [copyStatus, setCopyStatus] = useState<"idle" | "copied" | "failed">("idle");
  const [liveAnnouncement, setLiveAnnouncement] = useState("");
  const lastAnnouncementRef = useRef("");

  useEffect(() => {
    return () => {
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
    };
  }, []);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) {
      return;
    }

    if (isOpen && !dialog.open) {
      closingProgrammaticallyRef.current = false;
      dialog.returnValue = "";
      setCopyStatus("idle");
      setLiveAnnouncement("");
      dialog.showModal();
    } else if (!isOpen && dialog.open) {
      closingProgrammaticallyRef.current = true;
      dialog.close();
    }
  }, [isOpen]);

  useEffect(() => {
    if (isOpen && !isLoading && logBoxRef.current) {
      logBoxRef.current.scrollTop = logBoxRef.current.scrollHeight;
    }
  }, [isOpen, isLoading, logContent]);

  const handleClose = () => {
    const dialog = dialogRef.current;
    if (!dialog) {
      return;
    }
    dialog.returnValue = "";
    if (closingProgrammaticallyRef.current) {
      closingProgrammaticallyRef.current = false;
      return;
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

  const buildCopyText = (): string => {
    const parts: string[] = [];
    if (logContent.trim()) {
      parts.push(logContent.trimEnd());
    }
    const cleanContext = contextError?.trim();
    if (cleanContext) {
      parts.push(`--- Ошибка интерфейса (Frontend) ---\n${cleanContext}`);
    }
    return parts.join("\n\n");
  };

  const reportCopyOutcome = (ok: boolean) => {
    if (copyTimerRef.current !== null) {
      window.clearTimeout(copyTimerRef.current);
    }

    setCopyStatus(ok ? "copied" : "failed");
    let msg = ok ? "Лог скопирован в буфер обмена" : "Не удалось скопировать лог";
    if (msg === lastAnnouncementRef.current) {
      msg += "\u00A0";
    }
    lastAnnouncementRef.current = msg;
    setLiveAnnouncement("");
    window.requestAnimationFrame(() => setLiveAnnouncement(msg));

    copyTimerRef.current = window.setTimeout(() => {
      copyTimerRef.current = null;
      setCopyStatus("idle");
      setLiveAnnouncement("");
    }, COPY_FEEDBACK_TIMEOUT_MS);
  };

  const handleCopy = async () => {
    const payload = buildCopyText();
    if (!payload) {
      return;
    }

    try {
      await navigator.clipboard.writeText(payload);
      reportCopyOutcome(true);
    } catch {
      const fallbackOk = legacyCopyToClipboard(payload, dialogRef.current);
      reportCopyOutcome(fallbackOk);
    }
  };

  return (
    <dialog
      ref={dialogRef}
      {...({ closedby: "any" } as Record<string, string>)}
      aria-labelledby="log-viewer-title"
      onClose={handleClose}
      onPointerDown={handlePointerDown}
      onPointerUp={handlePointerUp}
      className="win-dialog m-auto w-[min(94vw,760px)] rounded-xl border border-[#424242] bg-[#252525] p-0 text-[#f3f3f3] shadow-2xl"
    >
      <div className="flex max-h-[82vh] flex-col">
        <div className="flex items-center justify-between gap-3 border-b border-[#343434] px-5 py-3.5">
          <div className="flex min-w-0 items-center gap-2.5">
            <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border border-[#3d3d3d] bg-[#1e1e1e] text-[#60cdff]">
              <FileText className="h-4 w-4" aria-hidden="true" />
            </div>
            <div className="min-w-0">
              <h2
                id="log-viewer-title"
                className="truncate text-base font-semibold text-[#f5f5f5]"
              >
                Диагностический лог
              </h2>
              <p className="truncate text-xs text-[#9c9c9c]">
                %LOCALAPPDATA%\Obnovshik\obnovshik.log
              </p>
            </div>
          </div>

          <button
            type="button"
            onClick={() => dialogRef.current?.close()}
            aria-label="Закрыть окно лога"
            className="win-btn flex h-8 w-8 shrink-0 cursor-pointer items-center justify-center rounded-md text-[#b0b0b0] transition-colors hover:bg-[#333333] hover:text-[#f5f5f5]"
          >
            <X className="h-4 w-4" aria-hidden="true" />
          </button>
        </div>

        <div className="flex min-h-0 flex-1 flex-col gap-3 p-5">
          {contextError && (
            <div className="rounded-lg border border-[#6b343d] bg-[#3a1f24] px-3 py-2 text-xs break-words text-[#ffb3ba]">
              <span className="font-medium">Текущая ошибка: </span>
              <span>{contextError}</span>
            </div>
          )}

          {loadError ? (
            <div
              role="alert"
              className="rounded-lg border border-[#6b343d] bg-[#3a1f24] px-3.5 py-3 text-xs break-words text-[#ffb3ba]"
            >
              {loadError}
            </div>
          ) : (
            <pre
              ref={logBoxRef}
              tabIndex={0}
              aria-label="Содержимое диагностического лога"
              className="min-h-[14rem] flex-1 overflow-auto rounded-lg border border-[#343434] bg-[#161616] p-3.5 font-mono text-xs leading-relaxed whitespace-pre-wrap break-words text-[#e0e0e0] select-text"
            >
              {isLoading ? "Чтение диагностического лога…" : logContent}
            </pre>
          )}

          {exportError && (
            <div
              role="alert"
              className="rounded-lg border border-[#6b343d] bg-[#3a1f24] px-3 py-2 text-xs break-words text-[#ffb3ba]"
            >
              {exportError}
            </div>
          )}
        </div>

        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-[#343434] px-5 py-3.5">
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => void handleCopy()}
              className="win-btn inline-flex min-h-8 cursor-pointer items-center gap-1.5 rounded-md border border-[#474747] bg-[#2e2e2e] px-3 py-1.5 text-xs font-medium text-[#f0f0f0] transition-colors hover:bg-[#383838]"
            >
              {copyStatus === "copied" ? (
                <Check className="h-3.5 w-3.5 shrink-0 text-[#7ae0a8]" aria-hidden="true" />
              ) : (
                <Copy className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
              )}
              <span>
                {copyStatus === "copied"
                  ? "Скопировано"
                  : copyStatus === "failed"
                    ? "Ошибка копирования"
                    : "Скопировать"}
              </span>
            </button>
            <span role="status" className="sr-only">
              {liveAnnouncement}
            </span>
          </div>

          <div className="flex flex-wrap items-center justify-end gap-2">
            <button
              type="button"
              onClick={onDownload}
              aria-disabled={isExporting}
              aria-busy={isExporting}
              className={`win-btn inline-flex min-h-8 items-center gap-1.5 rounded-md px-3.5 py-1.5 text-xs font-medium transition-colors ${
                isExporting
                  ? "cursor-default bg-[#2d4a57] text-[#a9cfe0]"
                  : "cursor-pointer bg-[#60cdff] text-[#001f2b] hover:bg-[#77d4ff] active:bg-[#4cbbe8]"
              }`}
            >
              <Download className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
              <span>{isExporting ? "Сохранение…" : "Скачать в Загрузки"}</span>
            </button>

            <button
              type="button"
              autoFocus
              onClick={() => dialogRef.current?.close()}
              className="win-btn min-h-8 cursor-pointer rounded-md border border-[#474747] bg-[#2e2e2e] px-3.5 py-1.5 text-xs font-medium text-[#f0f0f0] transition-colors hover:bg-[#383838]"
            >
              Закрыть
            </button>
          </div>
        </div>
      </div>
    </dialog>
  );
}
