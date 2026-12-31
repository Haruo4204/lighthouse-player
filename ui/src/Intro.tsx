import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { Brand } from "./Brand";
import styles from "./Brand.module.css";

/** One turn of the lamp. Loading runs behind it from the first moment. */
const TURN_MS = 1500;
/** Home is shown by then even if its pictures are still on the way. */
const LATEST_MS = 3200;
const LEAVE_MS = 640;

/**
 * The start of the app. The lamp lights the name, then the name takes its
 * place in the header while the page comes up from the dark. Any key or click
 * goes straight to the page.
 */
export function Intro({ ready, reduced, leaving, done }: {
  ready: boolean; reduced: boolean; leaving: () => void; done: () => void;
}) {
  const root = useRef<HTMLDivElement>(null);
  const dark = useRef<HTMLDivElement>(null);
  const brand = useRef<HTMLDivElement>(null);
  const [turned, setTurned] = useState(false);
  const [late, setLate] = useState(false);
  const [skipped, setSkipped] = useState(false);
  useLayoutEffect(() => {
    const lamp = brand.current?.querySelector("[data-lamp]")?.getBoundingClientRect();
    if (!lamp) return;
    root.current?.style.setProperty("--lamp-x", `${lamp.x + lamp.width / 2}px`);
    root.current?.style.setProperty("--lamp-y", `${lamp.y + lamp.height / 2}px`);
  }, []);
  useEffect(() => {
    const skip = () => setSkipped(true);
    const timers = [window.setTimeout(() => setTurned(true), reduced ? 300 : TURN_MS), window.setTimeout(() => setLate(true), LATEST_MS)];
    window.addEventListener("keydown", skip);
    window.addEventListener("pointerdown", skip);
    return () => {
      timers.forEach(window.clearTimeout);
      window.removeEventListener("keydown", skip);
      window.removeEventListener("pointerdown", skip);
    };
  }, []);
  const go = skipped || late || (ready && turned);
  useEffect(() => {
    const name = brand.current;
    if (!go || !name || !dark.current) return;
    // The page that follows has to be there before the name can go to it.
    flushSync(leaving);
    const place = document.querySelector<HTMLElement>("[data-welcome] [data-brand]") ?? document.querySelector<HTMLElement>("[data-mark] [data-brand]");
    // The drawing leads; in the page it stands alone, so the name stays behind.
    const box = name.getBoundingClientRect();
    const from = name.querySelector("svg")?.getBoundingClientRect() ?? box;
    const to = place?.querySelector("svg")?.getBoundingClientRect();
    const scale = to?.width && from.width ? to.width / from.width : 1;
    const duration = reduced ? 160 : LEAVE_MS;
    const options = { duration, easing: "cubic-bezier(.5, 0, .1, 1)", fill: "forwards" } as const;
    dark.current.animate([{ opacity: 1 }, { opacity: 0 }], { ...options, easing: "ease-in-out" });
    const word = name.querySelector("span");
    if (word && !place?.querySelector("span")) word.animate([{ opacity: 1 }, { opacity: 0 }], { duration: duration * .45, fill: "forwards" });
    const moved = !reduced && to?.width && from.width
      ? name.animate([{ transform: "none" },
        { transform: `translate(${to.x - box.x - (from.x - box.x) * scale}px, ${to.y - box.y - (from.y - box.y) * scale}px) scale(${scale})` }], options)
      : name.animate([{ opacity: 1 }, { opacity: 0 }], options);
    const timer = window.setTimeout(done, duration + 30);
    return () => { window.clearTimeout(timer); moved.cancel(); };
  }, [go]);
  return <div ref={root} className={styles.intro} data-calm={reduced} data-tauri-drag-region>
    <div ref={dark} className={styles.dark}><div className={styles.sweep} /></div>
    <div className={styles.place}><Brand ref={brand} className={styles.large} /></div>
  </div>;
}
