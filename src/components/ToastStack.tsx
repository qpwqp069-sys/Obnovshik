import { CheckCircle2, Info, X } from "lucide-react";
import type { ToastItem } from "../types/app";

interface ToastStackProps {
  toasts: ToastItem[];
  onDismiss: (id: number) => void;
}

export function ToastStack({ toasts, onDismiss }: ToastStackProps) {
  return (
    <div
      role="region"
      aria-label="Уведомления"
      aria-live="polite"
      className="pointer-events-none fixed right-4 bottom-4 z-40 flex flex-col items-end gap-1.5 select-none"
    >
      {toasts.map((toast) => {
        const isNeutral = toast.variant === "neutral";
        return (
          <div
            key={toast.id}
            data-closing={toast.isClosing ? "true" : "false"}
            className={`win-toast pointer-events-auto flex w-fit max-w-[min(clamp(16rem,32vw,26rem),calc(100vw-2rem))] items-center gap-2 rounded-md border px-3 py-1.5 shadow-lg backdrop-blur-xs ${
              isNeutral
                ? "border-[#454545] bg-[#252525]/95"
                : "border-[#2b6345] bg-[#182820]/95"
            }`}
          >
            {isNeutral ? (
              <Info
                className="h-3.5 w-3.5 shrink-0 text-[#b8b8b8]"
                aria-hidden="true"
              />
            ) : (
              <CheckCircle2
                className="h-3.5 w-3.5 shrink-0 text-[#7ae0a8]"
                aria-hidden="true"
              />
            )}
            <span
              className={`min-w-0 text-[clamp(0.75rem,0.7rem+0.25vw,0.875rem)] leading-snug break-words ${
                isNeutral ? "text-[#e5e5e5]" : "text-[#7ae0a8]"
              }`}
            >
              {toast.message}
            </span>
            <button
              type="button"
              onClick={() => onDismiss(toast.id)}
              aria-label="Закрыть уведомление"
              className={`ml-0.5 -mr-1 inline-flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded transition-colors ${
                isNeutral
                  ? "text-[#b0b0b0] hover:bg-[#3a3a3a] hover:text-[#f3f3f3]"
                  : "text-[#7ae0a8]/80 hover:bg-[#234733] hover:text-[#a8f0c8]"
              }`}
            >
              <X className="h-3 w-3" aria-hidden="true" />
            </button>
          </div>
        );
      })}
    </div>
  );
}
