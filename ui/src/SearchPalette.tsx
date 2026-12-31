import { useEffect, useId, useRef, useState } from "react";
import type { RefObject } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Clock3, Search, UserRound } from "lucide-react";
import type { HomeCard } from "./types/generated/HomeCard";
import { useHoverDisclosure } from "./hoverDisclosure";
import { GLIDE, Glass, useGlide } from "./glass";
import { artworkUrl } from "./homeArtwork";
import { usePerson } from "./person";
import { useTitleSearch } from "./titleSearch";
import styles from "./Workspace.module.css";
import shell from "./Home.module.css";

export const sectionNames = ["Home", "Movies", "TV Shows", "Anime", "Library", "Settings"] as const;
export type Section = typeof sectionNames[number];

/** Resting and open width of the search bar, px. */
const CLOSED = 175;
const OPEN = 420;

export function SearchPalette({ sample, open, showAll, field, reduced }: {
  sample?: HomeCard[] | undefined;
  open: (card: HomeCard) => void;
  /** Enter shows every match on a page of its own. */
  showAll: (term: string) => void;
  field: RefObject<HTMLInputElement | null>;
  reduced: boolean;
}) {
  const id = useId();
  const client = useQueryClient();
  const hover = useHoverDisclosure();
  const [focused, setFocused] = useState(false);
  const [input, setInput] = useState("");
  const [term, setTerm] = useState("");
  // The row chosen with the arrow keys; none until then.
  const [active, setActive] = useState(-1);
  const expanded = focused || hover.hovering;
  function close() {
    field.current?.blur();
    hover.dismiss();
    setFocused(false);
    setInput("");
  }
  useEffect(() => {
    const timer = window.setTimeout(() => { setTerm(input.trim()); setActive(-1); }, 220);
    return () => window.clearTimeout(timer);
  }, [input]);
  const recent = useQuery({ queryKey: ["recent"], enabled: focused, queryFn: () => invoke<string[]>("recent_searches") });
  const { cards, results } = useTitleSearch(term, focused, sample);
  const hits = term === input.trim() ? cards : [];
  // Asked less eagerly than the catalogs: half a name finds nobody.
  const [rested, setRested] = useState("");
  useEffect(() => {
    const timer = window.setTimeout(() => setRested(term), 350);
    return () => window.clearTimeout(timer);
  }, [term]);
  const person = usePerson(rested, focused && !sample && rested === term).data;
  function all(query: string) {
    remember(query);
    close();
    showAll(query);
  }
  const remember = (query: string) => void invoke<string[]>("record_search", { query })
    .then((value) => client.setQueryData(["recent"], value)).catch(() => {});
  const items: { label: string; card?: HomeCard; about?: string; action: () => void }[] = [
    ...(person && term === input.trim() ? [{
      label: person.name,
      about: [person.about, `${person.cards.length} titles`].filter(Boolean).join(" · "),
      action: () => all(term),
    }] : []),
    ...hits.slice(0, 40).map((card) => ({
      label: card.title,
      card,
      action: () => {
        remember(term);
        close();
        open(card);
      },
    })),
    ...(!term ? (recent.data ?? []).map((value) => ({ label: value, action: () => setInput(value) })) : []),
  ];
  const index = Math.min(active, items.length - 1);
  const anchor = useRef<HTMLDivElement>(null);
  const stage = useRef<HTMLDivElement>(null);
  const pill = useRef<HTMLDivElement>(null);
  const panel = useRef<HTMLDivElement>(null);
  // Both halves grow from the middle by the same amount.
  useGlide(expanded ? 1 : 0, reduced ? 1 : GLIDE, (value) => {
    const room = stage.current?.clientWidth;
    if (!room || !pill.current || !anchor.current) return;
    const width = CLOSED + (Math.min(OPEN, room - 60) - CLOSED) * value;
    pill.current.style.width = `${width}px`;
    pill.current.style.marginLeft = `${-width / 2}px`;
    anchor.current.style.setProperty("--open", value.toFixed(4));
  });
  useGlide(focused ? 1 : 0, reduced ? 1 : GLIDE, (value) => {
    const style = panel.current?.style;
    if (!style) return;
    style.setProperty("--glass-opacity", value.toFixed(4));
    style.transform = reduced ? "" : `translateY(${((1 - value) * -10).toFixed(2)}px) scale(${(.965 + .035 * value).toFixed(4)})`;
    style.visibility = value < .01 && !focused ? "hidden" : "visible";
  });
  return <div ref={anchor} className={shell.searchAnchor} data-expanded={expanded}
    onPointerEnter={(event) => {
    if (event.pointerType === "mouse") hover.enter();
  }} onPointerLeave={(event) => { if (event.pointerType === "mouse") hover.leave(); }}
    onFocus={() => setFocused(true)}
    onBlur={(event) => { if (!event.currentTarget.contains(event.relatedTarget)) setFocused(false); }}
    onKeyDown={(event) => { if (event.key === "Escape") { event.stopPropagation(); close(); } }}>
    <div ref={stage} className={shell.searchStage}>
    <div ref={pill} className={shell.search}>
      <Glass calm />
      <Search size={20} strokeWidth={1.75} aria-hidden="true" />
      <input ref={field} role="combobox" aria-label="Search titles" maxLength={120} autoComplete="off"
          placeholder="Search anything" aria-autocomplete="list" aria-controls={focused ? id : undefined}
          aria-expanded={focused} aria-activedescendant={focused && index >= 0 ? `${id}-${index}` : undefined}
          value={input} onChange={(event) => setInput(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "ArrowDown" || event.key === "ArrowUp") {
              event.preventDefault();
              const next = Math.max(-1, Math.min(items.length - 1, index + (event.key === "ArrowDown" ? 1 : -1)));
              setActive(next);
              document.getElementById(`${id}-${next}`)?.scrollIntoView({ block: "nearest" });
            } else if (event.key === "Enter" && !event.nativeEvent.isComposing) {
              event.preventDefault();
              const query = input.trim();
              const chosen = term === query ? items[index] : undefined;
              if (chosen) chosen.action();
              else if (query) all(query);
            }
          }} />
      <kbd aria-hidden="true">Ctrl K</kbd>
    </div>
    <div ref={panel} className={shell.searchResults}>
      <Glass calm />
      <div className={shell.resultsBody} inert={!focused}
        onMouseDown={(event) => { if (event.target instanceof HTMLElement && event.target.closest('[role="option"]')) event.preventDefault(); }}>
        {input.trim() && (term !== input.trim() || (results.isFetching && !hits.length) || (!hits.length && !results.isError)) && !person && <div role="status" className={styles.status}>
          {term !== input.trim() || results.isFetching ? "Searching…" : "No matching titles."}
        </div>}
        <ul role="listbox" id={id} aria-label="Title results" className={styles.list}>
          {items.map((item, position) => <li key={`${item.label}-${position}`} role="presentation">
            <button role="option" id={`${id}-${position}`} aria-selected={index === position} tabIndex={-1} onClick={item.action}>
              {item.card?.hasPoster ? <img src={artworkUrl(item.card, "thumb")} alt="" loading="lazy"
                onError={(event) => { event.currentTarget.hidden = true; }} /> : item.card ? <Search size={15} /> : item.about ? <span className={shell.person}><UserRound size={17} /></span> : <Clock3 size={15} />}
              <span>{item.label}{item.card && <small>{[item.card.year, item.card.anime ? "Anime" :
                item.card.kind === "movie" ? "Movie" : "TV Show"].filter(Boolean).join(" · ")}</small>}{item.about && <small>{item.about}</small>}</span>
            </button>
          </li>)}
        </ul>
        {!!hits.length && results.isFetching && <p role="status" className={shell.partial}>Looking for more…</p>}
        {!!term && !results.isFetching && (results.isError || results.data?.partial) && <p className={shell.partial}>Some catalogs did not answer.{" "}
          <button className={styles.textButton} onClick={() => void results.refetch()}>Retry</button></p>}
        {!term && !!recent.data?.length && <button className={styles.button} onClick={() =>
          void invoke("clear_recent_searches").then(() => client.setQueryData(["recent"], []))}>Clear recent searches</button>}
        {!term && !recent.data?.length && <p className={shell.partial}>Type a title to search everything at once.</p>}
      </div>
    </div>
    </div>
  </div>;
}
