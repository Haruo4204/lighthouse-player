import { getCurrentWindow } from "@tauri-apps/api/window";
import { Minus, Square, X } from "lucide-react";
import styles from "./Home.module.css";

export function WindowControls() {
  const window = getCurrentWindow();
  return <>
    <div className={styles.dragRegion} data-tauri-drag-region />
    <div className={styles.windowControls} aria-label="Window controls">
      <button type="button" title="Minimize" aria-label="Minimize" onClick={() => void window.minimize()}><Minus size={13} /></button>
      <button type="button" title="Maximize or restore" aria-label="Maximize or restore" onClick={() => void window.toggleMaximize()}><Square size={11} /></button>
      <button type="button" title="Close window" aria-label="Close window" onClick={() => void window.close()}><X size={13} /></button>
    </div>
  </>;
}
