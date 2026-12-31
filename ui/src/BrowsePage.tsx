import { useEffect, useMemo, useRef, useState } from "react";
import type { RefObject } from "react";
import { useInfiniteQuery, type QueryClient } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import type { BrowsePage as Page } from "./types/generated/BrowsePage";
import type { HomeCard } from "./types/generated/HomeCard";
import { addExtensionsNote } from "./AddExtensions";
import { CatalogGrid } from "./CatalogGrid";
import { GlassSelect } from "./GlassSelect";
import { CatalogHero } from "./CatalogHero";
import { withoutTwins } from "./homeArtwork";
import styles from "./Workspace.module.css";
import catalog from "./FeaturedCatalog.module.css";

type Kind = "Movies" | "TV Shows" | "Anime";
type Sort = "recommended" | "popularity" | "trending" | "newest" | "rating" | "title";

const sorts: readonly (readonly [Sort, string])[] = [["recommended", "Featured"], ["popularity", "Popularity"],
  ["trending", "Trending"], ["newest", "Newest"], ["rating", "Highest rated"], ["title", "Alphabetical"]];
const byTitle = new Intl.Collator("en", { sensitivity: "base", numeric: true, ignorePunctuation: true });
const today = new Date().toISOString().slice(0, 10);
const released = (card: HomeCard) => card.released ?? (card.year ? `${card.year}` : "");
const out = (card: HomeCard) => !card.upcoming && released(card) <= today;
const compare: Record<Sort, (a: HomeCard, b: HomeCard) => number> = {
  recommended: (a, b) => b.score - a.score || b.popularity - a.popularity,
  popularity: (a, b) => b.popularity - a.popularity,
  // What is not out yet can be awaited, but nobody is watching it.
  trending: (a, b) => Number(out(b)) - Number(out(a)) || b.trend - a.trend,
  newest: (a, b) => Number(out(b)) - Number(out(a)) || released(b).localeCompare(released(a)) || b.popularity - a.popularity,
  rating: (a, b) => b.acclaim - a.acclaim || b.popularity - a.popularity,
  title: (a, b) => byTitle.compare(a.title, b.title),
};
/** These read the whole list, so a page is not enough to answer them. */
const wholeList = new Set<Sort>(["popularity", "trending", "newest", "rating", "title"]);
/** A genre with fewer titles is not worth a place in the menu. */
const GENRE_MINIMUM = 3;

const browse = (section: Kind, cursor: string | null, retry = false) =>
  invoke<Page>("browse_page", { kind: section === "TV Shows" ? "series" : section.toLowerCase(), cursor, retry });
const FRESH_MS = 5 * 60_000;

/** Load the first page of each catalog, one after another, before it is opened. */
export async function prepareCatalogs(client: QueryClient) {
  for (const section of ["Movies", "TV Shows", "Anime"] as const) {
    await client.prefetchInfiniteQuery<Page, Error, Page, string[], string | null>({
      queryKey: ["browse", section],
      queryFn: ({ pageParam }) => browse(section, pageParam),
      initialPageParam: null,
      getNextPageParam: (page: Page) => page.next ?? undefined,
      staleTime: FRESH_MS,
    });
  }
}

export function BrowsePage({ section, sample, open, addExtensions, pageScroll, reduced = false }: {
  /** Set while there are no extensions. */
  addExtensions?: (() => void) | undefined;
  section: Kind; sample?: HomeCard[] | undefined; open: (card: HomeCard) => void;
  pageScroll?: RefObject<HTMLDivElement | null>; reduced?: boolean;
}) {
  const [sort, setSort] = useState<Sort>("recommended");
  const [genre, setGenre] = useState("");
  const retrying = useRef(false);
  const feed = useInfiniteQuery({
    queryKey: ["browse", section],
    queryFn: ({ pageParam }) => {
      const retry = retrying.current;
      retrying.current = false;
      return browse(section, pageParam, retry);
    },
    initialPageParam: null as string | null,
    getNextPageParam: (page) => page.next ?? undefined,
    enabled: !sample,
    staleTime: FRESH_MS,
  });
  const pages = feed.data?.pages ?? [];
  // Kept page by page: a later page joins the end, so what is on screen stays put.
  const batches = useMemo(() => {
    const seen = new Set<string>();
    return (sample ? [sample] : feed.data?.pages.map((page) => page.cards) ?? []).map((batch) => withoutTwins(batch.filter((card) =>
      section === "Anime" ? card.anime : !card.anime && card.kind === (section === "Movies" ? "movie" : "series")), seen));
  }, [feed.data, sample, section]);
  const genres = useMemo(() => {
    const count = new Map<string, number>();
    for (const name of batches.flat().flatMap((card) => card.genres)) count.set(name, (count.get(name) ?? 0) + 1);
    return [...count].filter(([name, titles]) => titles >= GENRE_MINIMUM || name === genre).map(([name]) => name).sort(byTitle.compare);
  }, [batches, genre]);
  const visible = useMemo(() => {
    const chosen = batches.map((batch) => batch.filter((card) => !genre || card.genres.includes(genre)));
    return wholeList.has(sort) ? chosen.flat().sort(compare[sort]) : chosen.flatMap((batch) => batch.sort(compare[sort]));
  }, [batches, genre, sort]);
  // A narrow filter, or an order over the whole list, needs more than one page.
  const { hasNextPage, isFetching, fetchNextPage, isError } = feed;
  const wanting = !!hasNextPage && !isFetching && !isError && pages.length < 8 && (visible.length < 30 || wholeList.has(sort));
  useEffect(() => { if (wanting) void fetchNextPage(); }, [wanting, fetchNextPage, pages.length]);
  const [artless, setArtless] = useState<ReadonlySet<string>>(new Set());
  const featured = useMemo(() => {
    const first = [...batches[0] ?? []].filter((card) => card.hasBackdrop && !card.upcoming && !artless.has(card.id)).sort(compare.recommended);
    return first[0] ?? batches[0]?.[0];
  }, [batches[0]?.[0]?.id, artless]);
  return <section className={pageScroll ? `${styles.page} ${catalog.page}` : styles.page}>
    <h1>{section}</h1>
    {addExtensions ? <>
      <p className={styles.status}>{addExtensionsNote}</p>
      <button className={`${styles.button} ${styles.primary}`} onClick={addExtensions}>Add extensions</button>
    </> : <>
    {pageScroll && <CatalogHero card={featured} open={open} reduced={reduced}
      artFailed={(card) => setArtless((known) => new Set(known).add(card.id))}
      label={section === "TV Shows" ? "Featured series" : "Featured movie"} />}
    <div className={styles.toolbar}>
      <GlassSelect label="Sort by" showLabel value={sort} options={sorts} onChange={(value) => setSort(value as Sort)} />
      <GlassSelect label="Genre" showLabel value={genre} onChange={setGenre}
        options={[["", "All genres"], ...genres.map((name) => [name, name] as const)]} />
      {!feed.isFetching && (feed.isError || visible.length < 12 && pages.some((page) => page.partial)) && <span className={styles.quiet} role="status">
        {visible.length ? "Some catalogs did not answer." : "The catalogs did not answer."}{" "}
        <button className={styles.textButton} onClick={() => { retrying.current = true; void (feed.isFetchNextPageError ? feed.fetchNextPage() : feed.refetch()); }}>Retry</button></span>}
    </div>
    {!sample && feed.isPending && <p className={styles.status} role="status">Loading catalogs…</p>}
    {visible.length > 0 && <CatalogGrid cards={visible} open={open} pageScroll={pageScroll}
      nearEnd={() => { if (hasNextPage && !isFetching && !isError) void fetchNextPage(); }} />}
    {visible.length === 0 && (sample || !feed.isFetching) && !feed.isError && <p className={styles.status}>
      No titles match this choice.
    </p>}
    {feed.isFetchingNextPage && <p className={`${styles.status} ${styles.gridFooter}`} role="status">Loading more titles…</p>}
    </>}
  </section>;
}
