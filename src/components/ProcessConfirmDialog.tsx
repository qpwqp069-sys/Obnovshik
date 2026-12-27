import { AlertTriangle } from "lucide-react";
import { useEffect, useRef } from "react";
import type { AppStatusDto } from "../types/app";

export type ProcessActionKind = "install" | "update" | "uninstall";

interface ProcessConfirmDialogProps {
  app: AppStatusDto | null;
  runningProcesses?: string[];
  actionKind?: ProcessActionKind;
  isClosingProcess: boolean;
  errorMessage: string | null;
  onConfirmCloseAndContinue: () => void;
  onCancel: () => void;
}

function getActionReasonText(actionKind: ProcessActionKind): string {
  switch (actionKind) {
    case "uninstall":
      return "Для корректного удаления программу необходимо закрыть.";
    case "install":
      return "Для корректной установки программу необходимо закрыть.";
    case "update":
      return "Для корректного обновления программу необходимо закрыть.";
  }
}

export function ProcessConfirmDialog({
  app,
  runningProcesses,
  actionKind = "update",
  isClosingProcess,
  errorMessage,
  onConfirmCloseAndContinue,
  onCancel,
}: ProcessConfirmDialogProps) {
  const processLabel =
    runningProcesses && runningProcesses.length > 0
      ? runningProcesses.join(", ")
      : (app?.process_name ?? "");
  const dialogRef = useRef<HTMLDialogElement>(null);
  const isClosingProcessRef = useRef(isClosingProcess);
  const appRef = useRef(app);

  useEffect(() => {
    isClosingProcessRef.current = isClosingProcess;
  }, [isClosingProcess]);

  useEffect(() => {
    appRef.current = app;
  }, [app]);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) {
      return;
    }

    if (app && !dialog.open) {
      dialog.returnValue = "";
      dialog.showModal();
    } else if (!app && dialog.open) {
      dialog.close();
    }
  }, [app]);

  const handleClose = () => {
    const dialog = dialogRef.current;
    if (!dialog) {
      return;
    }
    const reason = dialog.returnValue;
    dialog.returnValue = "";
    if (isClosingProcessRef.current && appRef.current) {
      if (!dialog.open) {
        try {
          dialog.showModal();
        } catch {
          // Диалог уже отключён от DOM.
        }
      }
      return;
    }
    if (reason !== "confirm" && appRef.current) {
      onCancel();
    }
  };

  return (
    <dialog
      ref={dialogRef}
      aria-labelledby="process-confirm-title"
      onCancel={(e) => {
        if (isClosingProcess) {
          e.preventDefault();
        }
      }}
      onClose={handleClose}
      className="win-dialog m-auto w-[min(92vw,440px)] rounded-xl border border-[#424242] bg-[#252525] p-5 text-[#f3f3f3] shadow-2xl"
    >
      <div className="flex items-start gap-3">
        <div className="mt-0.5 flex h-9 w-9 shrink-0 items-center justify-center rounded-lg border border-[#614a22] bg-[#362a16] text-[#ffd479]">
          <AlertTriangle className="h-5 w-5" aria-hidden="true" />
        </div>

        <div className="min-w-0 space-y-1.5">
          <h2
            id="process-confirm-title"
            className="text-base font-semibold text-[#f5f5f5]"
          >
            Программа «{app?.name ?? ""}» запущена
          </h2>
          <p className="text-sm leading-relaxed text-[#c2c2c2]">
            Обнаружен работающий процесс{" "}
            <code className="rounded bg-[#1c1c1c] px-1.5 py-0.5 text-xs text-[#e5e5e5]">
              {processLabel}
            </code>
            . {getActionReasonText(actionKind)}
          </p>
        </div>
      </div>

      {errorMessage && (
        <p
          role="alert"
          className="mt-3 rounded-lg border border-[#6b343d] bg-[#3a1f24] px-3 py-2 text-xs text-[#ffb3ba]"
        >
          {errorMessage}
        </p>
      )}

      <div className="mt-5 flex flex-wrap items-center justify-end gap-2.5">
        <button
          type="button"
          autoFocus
          onClick={() => {
            if (!isClosingProcess) {
              onCancel();
            }
          }}
          aria-disabled={isClosingProcess}
          className="win-btn min-h-9 cursor-pointer rounded-md border border-[#454545] bg-[#2e2e2e] px-3.5 py-1.5 text-sm font-medium text-[#e5e5e5] transition-colors hover:bg-[#383838]"
        >
          Отмена
        </button>

        <button
          type="button"
          onClick={() => {
            if (!isClosingProcess) {
              onConfirmCloseAndContinue();
            }
          }}
          aria-disabled={isClosingProcess}
          aria-busy={isClosingProcess}
          className={`win-btn min-h-9 rounded-md px-3.5 py-1.5 text-sm font-medium transition-colors ${
            isClosingProcess
              ? "cursor-default bg-[#2d4a57] text-[#a9cfe0]"
              : "cursor-pointer bg-[#60cdff] text-[#001f2b] hover:bg-[#77d4ff] active:bg-[#4cbbe8]"
          }`}
        >
          {isClosingProcess
            ? "Закрытие…"
            : "Закрыть программу и продолжить"}
        </button>
      </div>
    </dialog>
  );
}
