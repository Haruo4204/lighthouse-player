import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { BackdropSource } from "../glass";

const WIDTH = 368;

/**
 * A small, live copy of the picture for the glass to bend. The video is drawn
 * outside the page, so the page cannot sample it directly. Copies are made only
 * while controls are on screen, and less often when they are slow.
 */
export function useVideoPixels(active: boolean, still: boolean) {
  const [source, setSource] = useState<BackdropSource | null>(null);
  useEffect(() => {
    if (!active) return;
    let stopped = false;
    let timer = 0;
    async function copy() {
      const started = performance.now();
      try {
        const bytes = await invoke<ArrayBuffer>("player_frame", { width: WIDTH });
        if (stopped) return;
        if (bytes.byteLength > 8) {
          const head = new DataView(bytes);
          const width = head.getUint32(0, true);
          const height = head.getUint32(4, true);
          const picture = new ImageData(new Uint8ClampedArray(bytes, 8), width, height);
          setSource((old) => {
            const canvas = old?.el instanceof HTMLCanvasElement ? old.el : document.createElement("canvas");
            const reuse = !!old && old.width === width && old.height === height;
            if (!reuse) Object.assign(canvas, { width, height });
            canvas.getContext("2d", { alpha: false })?.putImageData(picture, 0, 0);
            if (!reuse) return { el: canvas, width, height, version: 1 };
            old.version++;
            return old;
          });
        }
      } catch {
        // No picture yet, or playback just ended: the next round tries again.
      }
      if (stopped) return;
      const cost = performance.now() - started;
      timer = window.setTimeout(() => void copy(), Math.max(still ? 400 : 60, cost * 1.3));
    }
    void copy();
    return () => { stopped = true; window.clearTimeout(timer); };
  }, [active, still]);
  return source;
}
