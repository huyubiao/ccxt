import { useId, useLayoutEffect, useRef, type ReactNode } from "react";
import styles from "./markets.module.css";

export default function RecordDialog({ title, subtitle, onClose, children }: {
  title: ReactNode; subtitle: ReactNode; onClose: () => void; children: ReactNode;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const drag = useRef<{ id: number; dx: number; dy: number } | null>(null);
  const heading = useId();

  function move(dialog: HTMLDialogElement, x: number, y: number) {
    const { clientWidth, clientHeight } = document.documentElement;
    dialog.style.margin = "0";
    dialog.style.inset = "auto";
    dialog.style.left = Math.max(0, Math.min(x, clientWidth - dialog.offsetWidth)) + "px";
    dialog.style.top = Math.max(0, Math.min(y, clientHeight - dialog.offsetHeight)) + "px";
  }

  useLayoutEffect(() => {
    const dialog = ref.current!;
    dialog.showModal();
    const fit = () => {
      if (!dialog.style.left) return;
      const { left, top } = dialog.getBoundingClientRect();
      move(dialog, left, top);
    };
    const observer = new ResizeObserver(fit);
    observer.observe(dialog);
    window.addEventListener("resize", fit);
    return () => {
      observer.disconnect();
      window.removeEventListener("resize", fit);
    };
  }, []);

  return <dialog ref={ref} className={styles.alertScoreDialog} aria-labelledby={heading} onClose={onClose}>
    <header className={styles.alertScoreHeader} title="按住标题栏拖动，双击回到中央"
      onPointerDown={(event) => {
        if (!event.isPrimary || event.button !== 0 || (event.target as Element).closest("button")) return;
        const rect = ref.current!.getBoundingClientRect();
        drag.current = { id: event.pointerId, dx: event.clientX - rect.left, dy: event.clientY - rect.top };
        event.currentTarget.setPointerCapture(event.pointerId);
      }}
      onPointerMove={(event) => {
        const start = drag.current;
        if (start?.id === event.pointerId) move(ref.current!, event.clientX - start.dx, event.clientY - start.dy);
      }}
      onLostPointerCapture={() => { drag.current = null; }}
      onDoubleClick={() => ref.current?.removeAttribute("style")}>
      <div><h3 id={heading}>{title}</h3><div>{subtitle}</div></div>
      <button type="button" onClick={() => ref.current?.close()}>关闭</button>
    </header>
    {children}
  </dialog>;
}
