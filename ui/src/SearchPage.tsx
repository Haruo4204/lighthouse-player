import { useMemo } from "react";
import type { RefObject } from "react";
import { ArrowLeft } from "lucide-react";
import type { HomeCard } from "./types/generated/HomeCard";
import { CatalogGrid } from "./CatalogGrid";
import { withoutTwins } from "./homeArtwork";
import { usePerson, type PersonLink } from "./person";
import { useTitleSearch } from "./titleSearch";
import styles from "./Workspace.module.css";
import catalog from "./FeaturedCatalog.module.css";

const count = (titles: number) => `${titles} ${titles === 1 ? "title" : "titles"}`;

/**
 * After Enter in the search bar: every title with that name, or the work of the person who has it.
 * After a name on a details page: that person's work alone.
 */
export function SearchPage({ term, person, sample, open, back, pageScroll }: {
  term: string; person?: PersonLink | undefined; sample?: HomeCard[] | undefined; open: (card: HomeCard) => void;
  back: { to: string; go: () => void }; pageScroll: RefObject<HTMLDivElement | null>;
}) {
  const titles = useTitleSearch(term, !person, person ? undefined : sample);
  const who = usePerson(person?.name ?? term, !sample, person?.title);
  const known = who.data ?? undefined;
  // Someone's work comes first, then whatever else carries the name.
  const cards = useMemo(() => {
    const work = known?.cards ?? [];
    if (person) return work;
    const seen = new Set(work.map((card) => card.id));
    return withoutTwins([...work, ...titles.cards.filter((card) => !seen.has(card.id))]);
  }, [known, person, titles.cards]);
  const looking = !sample && (who.isFetching || (!person && titles.results.isFetching));
  const failed = person ? who.isError : titles.results.isError || !!titles.results.data?.partial;
  // Until it is certain whether this is a person, titles would jump once their work arrives.
  const waiting = !sample && who.isLoading;
  return <section className={`${styles.page} ${catalog.page}`} aria-label="Search results">
    <h1 dir="auto">{known?.name ?? person?.name ?? `Results for “${term}”`}</h1>
    <div className={styles.toolbar}>
      <button className={`${styles.button} ${styles.back}`} onClick={back.go}><ArrowLeft size={17} aria-hidden="true" />{back.to}</button>
      <span className={styles.quiet} role="status">
        {known?.about && !waiting && `${known.about} · `}
        {cards.length && !waiting ? `${count(cards.length)}${looking ? ", looking for more…" : ""}`
          : looking ? "Searching…" : failed ? "" : person ? "No other films or shows were found." : "Nothing has this name."}
        {!looking && failed && <>{cards.length ? ". " : ""}{person ? "Their films and shows could not be loaded." : "Some catalogs did not answer."}{" "}
          <button className={styles.textButton} onClick={() => void (person ? who.refetch() : titles.results.refetch())}>Retry</button></>}
      </span>
    </div>
    {cards.length > 0 && !waiting && <CatalogGrid cards={cards} open={open} pageScroll={pageScroll} />}
  </section>;
}
