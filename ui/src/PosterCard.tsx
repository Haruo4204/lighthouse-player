import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ButtonHTMLAttributes, Ref } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useQueryClient } from "@tanstack/react-query";
import { Volume2, VolumeX } from "lucide-react";
import { useSpring } from "./glass";
import { prepareNow } from "./ahead";
import { artworkUrl } from "./homeArtwork";
import { makeRoom } from "./rowMotion";
import type { HomeCard } from "./types/generated/HomeCard";
import type { WatchDetails } from "./types/generated/WatchDetails";
import type { WatchTrailer } from "./types/generated/WatchTrailer";
import styles from "./PosterCard.module.css";

/** Resting on a card means interest; passing over it does not. How long to wait is separate from how fast SPRING opens. */
const INTENT_MS = 550;
/** Loading starts long before the card opens, so that it opens complete. */
const PREPARE_MS = 140;
/** The trailer is shown after this long, and gets ready out of sight before it. */
const TRAILER_MS = 4200;
const WARM_UP_MS = 1900;
/** YouTube covers the first seconds with its own title and buttons. */
const YOUTUBE_INTRO_MS = 3100;
/** About half a second and without overshoot: a whole row moves with it. */
const SPRING = { stiffness: 125, damping: 22, mass: 1 };
const CALM = { stiffness: 1400, damping: 80, mass: .5 };
const YOUTUBE = "https://www.youtube-nocookie.com";

/** Long enough to cross the gap between two cards. */
const LEAVE_MS = 160;

/**
 * The open card. It stays open while the pointer waits on another card of its
 * row, and closes as that one opens. If it closed at once, the row would slide
 * back and take the other card away from under the pointer.
 */
let held: { close: () => void; row: Element | null | undefined; timer: number } | undefined;

const smooth = (from: number, to: number, value: number) => {
  const t = Math.min(1, Math.max(0, (value - from) / (to - from)));
  return t * t * (3 - 2 * t);
};

/**
 * A poster that grows into a landscape banner while the pointer rests on it.
 * It is one element that changes width. The cards after it move right by the
 * same amount in the same frame, so nothing is ever covered.
 */
export function PosterCard({ card, open, button, ref }: {
  card: HomeCard; open: (card: HomeCard) => void;
  button?: ButtonHTMLAttributes<HTMLButtonElement>; ref?: Ref<HTMLButtonElement> | undefined;
}) {
  const client = useQueryClient();
  const surface = useRef<HTMLDivElement>(null);
  const timers = useRef<number[]>([]);
  const stop = useRef<() => void>(undefined);
  const geometry = useRef<{ width: number; grow: number; shift: number; item?: Element; row?: HTMLElement }>({ width: 0, grow: 0, shift: 0 });
  const [expanded, setExpanded] = useState(false);
  const [artWanted, setArtWanted] = useState(false);
  const [artFailed, setArtFailed] = useState(false);
  const [posterFailed, setPosterFailed] = useState(false);
  const [trailer, setTrailer] = useState<WatchTrailer>();
  const [due, setDue] = useState(false);
  const [reduced, setReduced] = useState(false);

  useSpring(expanded ? 1 : 0, reduced ? CALM : SPRING, (value) => {
    const style = surface.current?.style;
    if (!style || (!value && !style.width)) return;
    if (value < .002 && !expanded) {
      style.cssText = "";
      surface.current?.removeAttribute("data-open");
      settle();
      return;
    }
    const { width, grow, shift } = geometry.current;
    const size = Math.max(0, value);
    style.width = `${width + grow * size}px`;
    const { row, item } = geometry.current;
    if (row && item) makeRoom(row, item, grow * size, shift * size);
    style.setProperty("--art", String(smooth(.12, .72, value)));
    style.setProperty("--words", String(smooth(.55, 1, value)));
  });

  // One identity for the life of the card, so that `held` can recognise it.
  const closeRef = useRef(close);

  function settle() {
    const { row, item } = geometry.current;
    if (row && item) makeRoom(row, item, 0, 0);
  }

  function close() {
    timers.current.forEach(window.clearTimeout);
    timers.current = [];
    stop.current?.();
    stop.current = undefined;
    if (held?.close === closeRef.current) {
      window.clearTimeout(held.timer);
      held = undefined;
    }
    if (surface.current?.dataset.open) surface.current.dataset.open = "closing";
    setTrailer(undefined);
    setDue(false);
    setExpanded(false);
  }
  useLayoutEffect(() => () => {
    timers.current.forEach(window.clearTimeout);
    stop.current?.();
    if (held?.close === closeRef.current) held = undefined;
    settle();
  }, []);

  function leave() {
    if (held?.close !== closeRef.current) close();
    if (!held) return;
    window.clearTimeout(held.timer);
    held.timer = window.setTimeout(held.close, LEAVE_MS);
  }

  function rest(withTrailer: boolean) {
    const element = surface.current;
    if (!element) return;
    if (held) window.clearTimeout(held.timer);
    if (held?.close === closeRef.current) return;
    if (held && held.row !== element.closest("[data-row-item]")?.parentElement) held.close();
    timers.current.forEach(window.clearTimeout);
    timers.current = [];
    const calm = element.closest("[data-reduced]")?.getAttribute("data-reduced") === "true";
    setReduced(calm);
    const after = (delay: number, action: () => void) => timers.current.push(window.setTimeout(action, delay));
    after(INTENT_MS, () => {
      const slot = element.parentElement?.getBoundingClientRect();
      const edge = element.closest("[data-card-edge]")?.getBoundingClientRect();
      if (!slot) return;
      const item = element.closest("[data-row-item]");
      const row = item?.parentElement;
      const grow = slot.height * 16 / 9 - slot.width;
      // Where the card is once the row is back in place.
      const left = slot.left - (item instanceof HTMLElement ? Number.parseFloat(item.style.translate) || 0 : 0);
      const before = left - (edge?.left ?? 0);
      const overflow = edge ? left + slot.width + grow - edge.right : 0;
      // A card cut off on the left comes into view; one at the right end
      // takes its space from the cards before it.
      const shift = before < 0 ? before : Math.max(0, Math.min(overflow, before));
      geometry.current = { width: slot.width, grow, shift, ...(item && row ? { item, row } : {}) };
      held?.close();
      held = { close: closeRef.current, row, timer: 0 };
      element.dataset.open = "open";
      setExpanded(true);
    });
    // Ready by the time the viewer presses the card.
    after(PREPARE_MS, () => {
      if (card.hasBackdrop) setArtWanted(true);
      prepareNow(card);
      void client.prefetchQuery({
        queryKey: ["watch-details", card.id],
        queryFn: () => invoke<WatchDetails>("watch_details", { id: card.id }),
        staleTime: 10 * 60_000,
      });
    });
    if (withTrailer && !calm) {
      let cancelled = false;
      after(TRAILER_MS, () => setDue(true));
      after(WARM_UP_MS, () => void client.fetchQuery({
        queryKey: ["trailer", card.id],
        queryFn: () => invoke<WatchTrailer | null>("watch_trailer", { id: card.id }),
        staleTime: 10 * 60_000,
      }).then((found) => { if (found && !cancelled) setTrailer(found); }).catch(() => {}));
      const away = () => close();
      window.addEventListener("scroll", away, { capture: true, passive: true });
      window.addEventListener("blur", away);
      stop.current = () => {
        cancelled = true;
        window.removeEventListener("scroll", away, true);
        window.removeEventListener("blur", away);
      };
    }
  }

  const facts = [card.year, card.anime ? "Anime" : card.kind === "movie" ? "Movie" : "TV Show", card.genres[0],
    card.rating ? card.rating.toFixed(1) : undefined].filter(Boolean).join(" · ");
  const landscape = artWanted && !artFailed;
  return <div className={styles.slot}>
    <div ref={surface} className={styles.card} data-card
      onPointerEnter={(event) => { if (event.pointerType === "mouse") rest(true); }}
      // After a scroll or a rearranged row the pointer may already be here.
      onPointerMove={(event) => { if (event.pointerType === "mouse" && !timers.current.length) rest(true); }}
      onPointerLeave={leave}
      onFocus={(event) => { if (event.target.matches(":focus-visible") && !surface.current?.dataset.open) rest(false); }}
      onBlur={(event) => { if (!event.currentTarget.contains(event.relatedTarget) && !event.currentTarget.matches(":hover")) close(); }}>
      <button type="button" {...button} ref={ref} className={styles.hit} aria-label={card.title}
        onClick={() => { held?.close(); close(); open(card); }} />
      {landscape && <img className={styles.wide} crossOrigin="anonymous" src={artworkUrl(card, "landscape-2x")} alt="" decoding="async"
        onError={() => setArtFailed(true)} />}
      {card.hasPoster && !posterFailed
        ? <img crossOrigin="anonymous" className={`${styles.poster} ${landscape ? styles.leaves : ""}`} src={artworkUrl(card, "poster")}
            srcSet={`${artworkUrl(card, "poster")} 1x, ${artworkUrl(card, "poster-2x")} 2x`}
            alt="" loading="lazy" decoding="async" onError={() => setPosterFailed(true)} />
        : <span className={`${styles.fallback} ${landscape ? styles.leaves : ""}`}>{card.title}</span>}
      {trailer && <Trailer trailer={trailer} due={due} failed={() => setTrailer(undefined)} />}
      {artWanted || expanded ? <span className={styles.words} aria-hidden="true"><strong dir="auto">{card.title}</strong><small>{facts}</small></span> : null}
      {card.upcoming && <span className={styles.upcoming}>Upcoming</span>}
    </div>
  </div>;
}

/** Muted until the viewer asks for sound, and shown only once it really plays. */
function Trailer({ trailer, due, failed }: { trailer: WatchTrailer; due: boolean; failed: () => void }) {
  const [ready, setReady] = useState(false);
  const playing = ready && due;
  const video = useRef<HTMLVideoElement>(null);
  const [muted, setMuted] = useState(true);
  const frame = useRef<HTMLIFrameElement>(null);
  const tell = (message: object) => frame.current?.contentWindow?.postMessage(JSON.stringify(message), YOUTUBE);
  useEffect(() => {
    if (trailer.file) return;
    let timer = 0;
    const heard = (event: MessageEvent) => {
      if (event.origin !== YOUTUBE || event.source !== frame.current?.contentWindow || typeof event.data !== "string") return;
      try {
        const message = JSON.parse(event.data) as { event?: string; info?: { playerState?: number } | number };
        if (message.event === "onError") failed();
        const state = typeof message.info === "object" ? message.info?.playerState : undefined;
        if (state === 1) timer ||= window.setTimeout(() => setReady(true), YOUTUBE_INTRO_MS);
        if (state === 0) failed();
      } catch {
        // Not a player message.
      }
    };
    window.addEventListener("message", heard);
    return () => { window.clearTimeout(timer); window.removeEventListener("message", heard); };
  }, [trailer]);
  useEffect(() => {
    if (!due || !video.current) return;
    void video.current.play().catch(failed);
  }, [due]);
  return <span className={styles.trailer} data-playing={playing}>
    {trailer.file
      ? <video ref={video} src={trailer.file} preload="auto" muted={muted} playsInline onPlaying={() => setReady(true)} onEnded={failed} onError={failed} />
      : <iframe ref={frame} title="Trailer" tabIndex={-1} allow="autoplay; encrypted-media" referrerPolicy="strict-origin-when-cross-origin"
          src={`${YOUTUBE}/embed/${trailer.youtube}?autoplay=1&mute=1&controls=0&playsinline=1&rel=0&disablekb=1&fs=0&iv_load_policy=3&enablejsapi=1&origin=${encodeURIComponent(location.origin)}`}
          onLoad={() => tell({ event: "listening", id: 1, channel: "widget" })} />}
    {playing && <button type="button" tabIndex={-1} aria-label={muted ? "Turn trailer sound on" : "Turn trailer sound off"} onClick={() => {
      tell({ event: "command", func: muted ? "unMute" : "mute", args: [] });
      setMuted(!muted);
    }}>{muted ? <VolumeX size={16} /> : <Volume2 size={16} />}</button>}
  </span>;
}
