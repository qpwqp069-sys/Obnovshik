import { Gift, X } from "lucide-react";
import { useEffect, useRef } from "react";

interface SecretNoticeModalProps {
  isOpen: boolean;
  onAcknowledge: () => void;
}

export function SecretNoticeModal({
  isOpen,
  onAcknowledge,
}: SecretNoticeModalProps) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const pressedOutsideRef = useRef(false);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) {
      return;
    }

    if (isOpen && !dialog.open) {
      dialog.returnValue = "";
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
    onAcknowledge();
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

  return (
    <dialog
      ref={dialogRef}
      {...({ closedby: "any" } as Record<string, string>)}
      aria-labelledby="secret-notice-title"
      onClose={handleClose}
      onPointerDown={handlePointerDown}
      onPointerUp={handlePointerUp}
      className="win-dialog m-auto w-[min(92vw,500px)] rounded-xl border border-[#424242] bg-[#252525] p-0 text-[#f3f3f3] shadow-2xl"
    >
      <div className="flex flex-col">
        <div className="flex items-center justify-between gap-3 border-b border-[#343434] px-5 py-3.5">
          <div className="flex min-w-0 items-center gap-2.5">
            <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border border-[#2a5e78] bg-[#152d3a] text-[#60cdff]">
              <Gift className="h-4 w-4" aria-hidden="true" />
            </div>
            <h1
              id="secret-notice-title"
              className="truncate text-base font-semibold text-[#f5f5f5]"
            >
              Спасибо за 1 000 просмотров!
            </h1>
          </div>

          <button
            type="button"
            onClick={() => dialogRef.current?.close()}
            aria-label="Закрыть сообщение"
            className="win-btn flex h-8 w-8 shrink-0 cursor-pointer items-center justify-center rounded-md text-[#b0b0b0] transition-colors hover:bg-[#333333] hover:text-[#f5f5f5]"
          >
            <X className="h-4 w-4" aria-hidden="true" />
          </button>
        </div>

        <div className="space-y-3 p-5 text-[13px] leading-relaxed text-[#d6d6d6]">
          <p>
            Этот секретный раздел — небольшой подарок в честь 1К просмотров на видео. Спасибо каждому, кто смотрит и ввёл промокод!
          </p>
          <p>
            Скажу честно: здесь собраны обычные игры и приложения с GitHub, плюс моя игра. Некоторые из них могут показаться не самыми красивыми или интересными — просто хотелось отметить эту цифру чем-то необычным, так что заранее не судите строго.
          </p>
          <p className="text-xs text-[#a6a6a6]">
            P.S. Эта вкладка и система промокодов — временные, в следующих обновлениях они пропадут.
          </p>
        </div>

        <div className="flex items-center justify-end border-t border-[#343434] px-5 py-3.5">
          <button
            type="button"
            autoFocus
            onClick={() => dialogRef.current?.close()}
            className="win-btn min-h-8 cursor-pointer rounded-md bg-[#60cdff] px-5 py-1.5 text-xs font-medium text-[#001f2b] transition-colors hover:bg-[#77d4ff] active:bg-[#4cbbe8]"
          >
            ОК
          </button>
        </div>
      </div>
    </dialog>
  );
}
