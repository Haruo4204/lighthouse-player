import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useQueryClient } from "@tanstack/react-query";
import { AnimatePresence, motion, type MotionStyle } from "motion/react";
import { Check } from "lucide-react";
import { Brand } from "./Brand";
import { Glass } from "./glass";
import { artworkUrl, withoutTwins } from "./homeArtwork";
import type { HomeArrangement } from "./types/generated/HomeArrangement";
import type { HomeCard } from "./types/generated/HomeCard";
import styles from "./WelcomePage.module.css";

const MOST = 48;
const FANNED = 5;
const DRAFT_MS = 350;
const LEAVE_MS = 620;
/** Home gets this long to show its picture before the page leaves anyway. */
const PATIENCE_MS = 1200;
const LIVELY = { type: "spring", stiffness: 420, damping: 26, mass: .9 } as const;

/**
 * The first thing a new viewer sees, once. Home is arranged behind it with
 * every pick, so it is complete when this page leaves.
 */
export function WelcomePage({ cards, reduced, ready, leaving, done }: {
  cards: HomeCard[]; reduced: boolean;
  /** Home has a picture to show. */
  ready: boolean;
  leaving: () => void; done: () => void;
}) {
  const client = useQueryClient();
  const root = useRef<HTMLDivElement>(null);
  const [picked, setPicked] = useState<readonly string[]>([]);
  const [finishing, setFinishing] = useState(false);
  const [settled, setSettled] = useState(false);
  const [broken, setBroken] = useState<ReadonlySet<string>>(new Set());
  const [problem, setProblem] = useState("");

  // Catalogs answer one after another. Until the viewer moves, the page may
  // still be arranged. From then on a poster stays where it is, and later ones
  // fill the page up behind it.
  const [touched, setTouched] = useState(false);
  const order = useRef(new Map<string, HomeCard>());
  const titles = useMemo(() => {
    if (!touched) order.current.clear();
    for (const card of withoutTwins(cards.filter((card) => card.hasPoster))) {
      if (order.current.size < MOST && !order.current.has(card.id)) order.current.set(card.id, card);
    }
    return withoutTwins([...order.current.values()]).filter((card) => !broken.has(card.id));
  }, [cards, broken]);

  useEffect(() => {
    if (!picked.length) return;
    let current = true;
    const timer = window.setTimeout(() => {
      void invoke<HomeArrangement>("home_personal", { draft: picked })
        .then((home) => { if (current) client.setQueryData(["home-personal"], home); }).catch(() => {});
    }, DRAFT_MS);
    return () => { current = false; window.clearTimeout(timer); };
  }, [picked, client]);

  function toggle(id: string) {
    setPicked((before) => before.includes(id) ? before.filter((other) => other !== id) : [...before, id]);
  }
  async function finish(ids: readonly string[]) {
    if (finishing) return;
    setFinishing(true);
    setProblem("");
    try {
      await invoke("welcome_finish", { ids });
      await client.fetchQuery({ queryKey: ["home-personal"], queryFn: () => invoke<HomeArrangement>("home_personal", { draft: null }) });
      setSettled(true);
    } catch (error) {
      setProblem(String(error));
      setFinishing(false);
    }
  }
  const [patient, setPatient] = useState(true);
  useEffect(() => {
    if (!settled) return;
    const timer = window.setTimeout(() => setPatient(false), PATIENCE_MS);
    return () => window.clearTimeout(timer);
  }, [settled]);
  const go = settled && (ready || !patient);
  useEffect(() => {
    if (!go) return;
    leaving();
    const duration = reduced ? 160 : LEAVE_MS;
    root.current?.animate(reduced ? [{ opacity: 1 }, { opacity: 0 }]
      : [{ opacity: 1, transform: "none" }, { opacity: 0, transform: "scale(1.045)" }],
    { duration, easing: "cubic-bezier(.4, 0, .2, 1)", fill: "forwards" });
    const timer = window.setTimeout(done, duration);
    return () => window.clearTimeout(timer);
  }, [go]);

  const last = titles.find((card) => card.id === picked.at(-1));
  const fan = picked.slice(-FANNED).flatMap((id) => titles.find((card) => card.id === id) ?? []);
  return <div ref={root} className={styles.page} data-welcome data-reduced={reduced} role="dialog"
    onPointerMove={(event) => { if (event.movementX || event.movementY) setTouched(true); }} onPointerDown={() => setTouched(true)}
    onWheel={() => setTouched(true)} onKeyDown={() => setTouched(true)} aria-modal="true" aria-labelledby="welcome-title">
    <div className={styles.light} aria-hidden="true">
      <AnimatePresence>
        {last && <motion.img key={last.id} src={artworkUrl(last, "poster")} alt="" crossOrigin="anonymous"
          initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }} transition={{ duration: reduced ? 0 : 1.1 }} />}
      </AnimatePresence>
    </div>
    <div className={styles.wall}>
      <header className={styles.top}>
        <Brand />
        <h1 id="welcome-title">Make it yours.</h1>
        <p>Choose a few titles you love.</p>
      </header>
      <div className={styles.posters} data-any={picked.length > 0}>
        {titles.map((card, index) => {
          const chosen = picked.includes(card.id);
          return <motion.button key={card.id} type="button" className={styles.poster} aria-pressed={chosen} aria-label={card.title}
            style={{ "--late": `${Math.min(index, 20) * 28}ms` } as MotionStyle} disabled={finishing}
            initial={false} animate={{ scale: chosen ? .93 : 1 }} {...(reduced ? {} : { whileTap: { scale: .9 } })}
            transition={reduced ? { duration: 0 } : LIVELY} onClick={() => toggle(card.id)}>
            <img src={artworkUrl(card, "poster")} srcSet={`${artworkUrl(card, "poster")} 1x, ${artworkUrl(card, "poster-2x")} 2x`}
              alt="" crossOrigin="anonymous" decoding="async" loading={index < 24 ? "eager" : "lazy"}
              onLoad={(event) => { event.currentTarget.dataset.loaded = ""; }}
              onError={() => { if (!chosen) setBroken((known) => new Set(known).add(card.id)); }} />
            <AnimatePresence>
              {chosen && <motion.span className={styles.mark} aria-hidden="true"
                initial={{ scale: reduced ? 1 : .2 }} animate={{ scale: 1 }} exit={{ scale: reduced ? 1 : 0 }}
                transition={reduced ? { duration: 0 } : LIVELY}><Glass /><Check size={20} strokeWidth={2.6} /></motion.span>}
            </AnimatePresence>
          </motion.button>;
        })}
      </div>
      {!titles.length && <p className={styles.empty} role="status">Finding titles</p>}
    </div>
    <div className={styles.dock}>
      <Glass calm />
      <div className={styles.fan} aria-hidden="true">
        <AnimatePresence initial={false} mode="popLayout">
          {fan.map((card) => <motion.img key={card.id} layout={!reduced} src={artworkUrl(card, "poster")} alt="" crossOrigin="anonymous"
            initial={{ opacity: 0, y: reduced ? 0 : -26, scale: reduced ? 1 : 1.35 }} animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, scale: reduced ? 1 : .6 }} transition={reduced ? { duration: 0 } : LIVELY} />)}
        </AnimatePresence>
      </div>
      <span className={styles.count} role="status">{problem || (picked.length ? `${picked.length} chosen` : "")}</span>
      <button type="button" className={styles.skip} disabled={finishing} onClick={() => void finish([])}>Skip</button>
      <button type="button" className={styles.go} disabled={finishing || !picked.length} onClick={() => void finish(picked)}>Continue</button>
    </div>
  </div>;
}
