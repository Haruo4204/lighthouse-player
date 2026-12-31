import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ButtonHTMLAttributes, CSSProperties, KeyboardEvent, ReactNode, RefObject } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { useAhead } from "./ahead";
import { PosterCard } from "./PosterCard";
import type { HomeCard } from "./types/generated/HomeCard";
import styles from "./Workspace.module.css";
import catalog from "./FeaturedCatalog.module.css";

export function CatalogGrid({ cards, open, action, pageScroll, nearEnd }: {
  nearEnd?: (() => void) | undefined;
  cards: HomeCard[];
  open: (card: HomeCard) => void;
  action?: ((card: HomeCard) => ReactNode) | undefined;
  pageScroll?: RefObject<HTMLDivElement | null> | undefined;
}) {
  const viewport = useRef<HTMLDivElement>(null);
  const measureGrid = useRef<HTMLDivElement>(null);
  const requestedFocus = useRef<number | undefined>(undefined);
  const [active, setActive] = useState(0);
  const [size, setSize] = useState({ columns: 5, height: 286 });
  const [scrollMargin, setScrollMargin] = useState(0);
  useEffect(() => {
    if (pageScroll) return;
    const element = viewport.current;
    if (!element) return;
    const observer = new ResizeObserver(([entry]) => {
      const width = entry?.contentRect.width;
      if (!width) return;
      const columns = Math.max(2, Math.floor((width + 16) / 185));
      setSize({ columns, height: (width - 16 * (columns - 1)) / columns * 1.5 + (action ? 76 : 52) });
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, [action, pageScroll]);
  useLayoutEffect(() => {
    const scroll = pageScroll?.current;
    const grid = viewport.current;
    const measure = measureGrid.current;
    if (!scroll || !grid || !measure) return;
    function update() {
      if (!scroll || !grid || !measure) return;
      const rules = getComputedStyle(measure);
      const columns = rules.gridTemplateColumns.split(" ").map(Number.parseFloat).filter(Number.isFinite);
      const poster = columns[0];
      if (poster === undefined) return;
      const height = poster * 1.5 + Number.parseFloat(rules.getPropertyValue("--poster-label-height")) +
        Number.parseFloat(rules.rowGap);
      setSize((previous) => previous.columns === columns.length && previous.height === height
        ? previous : { columns: columns.length, height });
      setScrollMargin(grid.getBoundingClientRect().top - scroll.getBoundingClientRect().top + scroll.scrollTop);
    }
    update();
    const observer = new ResizeObserver(update);
    observer.observe(scroll);
    if (grid.parentElement) observer.observe(grid.parentElement);
    return () => observer.disconnect();
  }, [pageScroll]);
  const virtual = useVirtualizer({
    count: Math.ceil(cards.length / size.columns),
    getScrollElement: () => pageScroll?.current ?? viewport.current,
    scrollMargin,
    estimateSize: () => size.height,
    overscan: 2,
  });
  useEffect(() => { virtual.measure(); }, [size.height, virtual]);
  const lastRow = virtual.getVirtualItems().at(-1)?.index ?? 0;
  const atEnd = lastRow >= virtual.options.count - 3;
  const reachedEnd = useRef(nearEnd);
  reachedEnd.current = nearEnd;
  useEffect(() => { if (atEnd) reachedEnd.current?.(); }, [atEnd, cards.length]);
  const tabStop = Math.min(active, cards.length - 1);
  const rows = virtual.getVirtualItems();
  const top = pageScroll?.current?.scrollTop ?? 0;
  const first = rows.find((row) => row.end > top)?.index ?? 0;
  useAhead("grid", cards.slice(first * size.columns, (first + 2) * size.columns).map((card) => card.id), true);
  function navigate(event: KeyboardEvent<HTMLButtonElement>, index: number) {
    const next = ({ ArrowLeft: index - 1, ArrowRight: index + 1, ArrowUp: index - size.columns,
      ArrowDown: index + size.columns, Home: 0, End: cards.length - 1 } as Record<string, number>)[event.key];
    if (next == null) return;
    event.preventDefault();
    const target = Math.max(0, Math.min(cards.length - 1, next));
    if (target === index) return;
    setActive(target);
    const current = viewport.current?.querySelector<HTMLButtonElement>(`[data-tile-index="${target}"]`);
    if (current) current.focus();
    else {
      requestedFocus.current = target;
      virtual.scrollToIndex(Math.floor(target / size.columns));
    }
  }
  return <div className={pageScroll ? catalog.viewport : styles.gridViewport} ref={viewport} aria-label="Titles" data-card-edge
    style={pageScroll ? undefined : { maxHeight: virtual.getTotalSize() || undefined }}>
    {pageScroll && <div className={catalog.measureGrid} ref={measureGrid} aria-hidden="true" />}
    <div className={styles.gridTrack} style={{ height: virtual.getTotalSize(), "--columns": size.columns } as CSSProperties}>
      {virtual.getVirtualItems().map((row) => (
        <div className={pageScroll ? catalog.row : styles.gridRow} key={row.key}
          style={{ transform: `translateY(${row.start - scrollMargin}px)` }}>
          {cards.slice(row.index * size.columns, (row.index + 1) * size.columns).map((card, offset) => {
            const index = row.index * size.columns + offset;
            return <div className={styles.tile} key={card.id} data-row-item>
              <PosterCard card={card} open={open}
                ref={(button) => {
                  if (button && requestedFocus.current === index) {
                    requestedFocus.current = undefined;
                    button.focus();
                  }
                }}
                button={{ tabIndex: index === tabStop ? 0 : -1, "data-tile-index": index,
                  onFocus: () => setActive(index), onKeyDown: (event) => navigate(event, index) } as ButtonHTMLAttributes<HTMLButtonElement>} />
              <span className={styles.tileTitle} aria-hidden="true">{card.title}</span>
              {action?.(card)}
            </div>;
          })}
        </div>
      ))}
    </div>
  </div>;
}
