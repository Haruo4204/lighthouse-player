import { useEffect, useRef, useState } from "react";
import type { CSSProperties, ReactNode } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { ChevronLeft, ChevronRight } from "lucide-react";

import { useAhead } from "./ahead";
import workspace from "./Workspace.module.css";
import styles from "./Home.module.css";

/** One row of cards that scrolls on its own. */
export function Shelf<T>({
  title, cards, landscape = false, name, render, more, fetching, error, reduced, ahead,
}: {
  /** The title to have ready before this item is opened. */
  ahead: (item: T) => string;
  title: string;
  cards: T[];
  landscape?: boolean;
  more?: (() => void) | undefined;
  fetching?: boolean;
  error?: boolean;
  reduced?: boolean;
  name: (item: T) => string;
  render: (item: T) => ReactNode;
}) {
  const strip = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState({ width: 209, gap: 22 });
  useEffect(() => {
    const element = strip.current;
    if (!element) return;
    const observer = new ResizeObserver(([entry]) => {
      if (!entry) return;
      const viewport = entry.contentRect.width;
      const gap = Number.parseFloat(getComputedStyle(element).getPropertyValue("--card-gap")) || 22;
      const count = Math.max(1, Math.min(5, Math.floor((viewport + gap) / (236 + gap))),
        Math.ceil((viewport + gap) / (360 + gap)));
      const posterWidth = Number.parseFloat(getComputedStyle(element).getPropertyValue("--poster-width")) || 195;
      const width = landscape ? Math.max(204, (viewport + gap) / count - gap) : posterWidth;
      setSize({ width, gap });
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, [landscape]);

  const range = useVirtualizer({
    horizontal: true,
    count: cards.length,
    getScrollElement: () => strip.current,
    estimateSize: () => size.width,
    getItemKey: (index) => {
      const card = cards[index];
      return card ? name(card) : index;
    },
    gap: size.gap,
    overscan: 2,
  });
  useEffect(() => { range.measure(); }, [range, size.width, size.gap]);

  const [seen, setSeen] = useState(false);
  useEffect(() => {
    const element = strip.current;
    if (!element) return;
    const observer = new IntersectionObserver(([entry]) => setSeen(!!entry?.isIntersecting), { threshold: .2 });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  const start = range.scrollOffset ?? 0;
  useAhead(title, range.getVirtualItems().filter((entry) => entry.end > start)
    .flatMap((entry) => { const card = cards[entry.index]; return card ? [ahead(card)] : []; }).slice(0, 8), seen);

  const [edges, setEdges] = useState({ back: false, forward: false });
  useEffect(() => {
    const element = strip.current;
    if (!element) return;
    const update = () => {
      const back = element.scrollLeft > 2;
      const forward = element.scrollWidth - element.clientWidth - element.scrollLeft > 2;
      setEdges((previous) => previous.back === back && previous.forward === forward ? previous : { back, forward });
    };
    const resize = new ResizeObserver(update);
    resize.observe(element);
    element.addEventListener("scroll", update, { passive: true });
    update();
    return () => { resize.disconnect(); element.removeEventListener("scroll", update); };
  }, [cards.length, size]);
  function scroll(direction: number) {
    const element = strip.current;
    element?.scrollBy({ left: direction * element.clientWidth * .8, behavior: reduced ? "instant" : "smooth" });
  }

  return (
    <section className={styles.shelf} aria-label={title}>
      <div className={styles.shelfHeading}>
        <h2>{title}</h2>
        <div className={styles.shelfArrows}>
          {(edges.back || edges.forward || more) && <>
            <button aria-label={`Previous ${title} titles`} disabled={!edges.back}
              onClick={() => scroll(-1)}><ChevronLeft size={17} /></button>
            <button aria-label={`Next ${title} titles`} disabled={!edges.forward && (!more || fetching)}
              onClick={() => edges.forward ? scroll(1) : more?.()}><ChevronRight size={17} /></button>
          </>}
        </div>
      </div>
      <div className={styles.strip} ref={strip} data-card-edge onScroll={(event) => {
        const element = event.currentTarget;
        if (!fetching && !error && element.scrollLeft > 0 &&
          element.scrollWidth - element.scrollLeft - element.clientWidth < size.width * 2) more?.();
      }}>
        <div
          className={landscape ? styles.landscapeTrack : styles.posterTrack}
          style={{ width: range.getTotalSize(), "--card-width": `${size.width}px` } as CSSProperties}
        >
          {range.getVirtualItems().map((entry) => {
            const card = cards[entry.index];
            return card && <div className={styles.shelfItem} key={entry.key} data-row-item
              style={{ width: entry.size, transform: `translateX(${entry.start}px)` }}>
              {render(card)}
            </div>;
          })}
        </div>
      </div>
      {error && <button className={workspace.button} onClick={more}>Retry collection</button>}
    </section>
  );
}
