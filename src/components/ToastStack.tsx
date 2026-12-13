import { CheckCircle2, Info } from "lucide-react";
import type { ToastItem } from "../types/app";

interface ToastStackProps {
  toasts: ToastItem[];
}

export function ToastStack({ toasts }: ToastStackProps) {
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
            className={`win-toast flex w-fit max-w-[min(clamp(16rem,32vw,26rem),calc(100vw-2rem))] items-center gap-2 rounded-md border px-3 py-1.5 shadow-lg backdrop-blur-xs ${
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
              className={`text-[clamp(0.75rem,0.7rem+0.25vw,0.875rem)] leading-snug break-words ${
                isNeutral ? "text-[#e5e5e5]" : "text-[#7ae0a8]"
              }`}
            >
              {toast.message}
            </span>
          </div>
        );
      })}
    </div>
  );
}
