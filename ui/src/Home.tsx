import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { CSSProperties, ReactNode } from "react";
import type { MotionStyle } from "motion/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useInfiniteQuery, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { AnimatePresence, motion, useReducedMotion, useScroll, useTransform } from "motion/react";
import { Check, Info, Play, Plus } from "lucide-react";

import type { HomeCard } from "./types/generated/HomeCard";
import type { HomeProgress } from "./types/generated/HomeProgress";
import type { HomeSnapshot } from "./types/generated/HomeSnapshot";
import type { StartupInfo } from "./types/generated/StartupInfo";
import { artworkUrl, inspectArtwork, withoutTwins } from "./homeArtwork";
import { Details, type Watching } from "./Details";
import { BrowsePage, prepareCatalogs } from "./BrowsePage";
import { LibraryPage } from "./LibraryPage";
import type { PersonLink } from "./person";
import { addExtensionsNote, useNoExtensions } from "./AddExtensions";
import { SearchPage } from "./SearchPage";
import { SearchPalette, sectionNames, type Section } from "./SearchPalette";
import { NavigationRail } from "./NavigationRail";
import { Glass } from "./glass";
import { Brand } from "./Brand";
import { Intro } from "./Intro";
import { prepareNow } from "./ahead";
import { WelcomePage } from "./WelcomePage";
import type { HomeArrangement } from "./types/generated/HomeArrangement";
import type { Welcome } from "./types/generated/Welcome";
import { SettingsPage, type SectionName } from "./SettingsPage";
import type { SettingsView } from "./types/generated/SettingsView";
import workspace from "./Workspace.module.css";
import styles from "./Home.module.css";
import { WindowControls } from "./WindowControls";
import { Player } from "./player/Player";
import { usePlayback } from "./player/playback";
import { PosterCard } from "./PosterCard";
import { Shelf } from "./Shelf";
import type { WatchDetails } from "./types/generated/WatchDetails";
import type { BrowsePage as BrowseResult } from "./types/generated/BrowsePage";
import type { HomeShelf } from "./types/generated/HomeShelf";

function Landscape({ card }: { card: HomeCard }) {
  const [failed, setFailed] = useState(false);
  const src = artworkUrl(card, "landscape");
  if (failed || !card.hasBackdrop) {
    return <span className={styles.posterLabel}>{card.title}</span>;
  }
  return <img alt="" crossOrigin="anonymous" src={src} srcSet={`${src} 1x, ${artworkUrl(card, "landscape-2x")} 2x`}
    loading="lazy" decoding="async" onError={() => setFailed(true)} />;
}

function CatalogShelf({ shelf, render, reduced }: {
  shelf: HomeShelf; render: (card: HomeCard) => ReactNode; reduced: boolean;
}) {
  const feed = useInfiniteQuery({
    queryKey: ["home-shelf", shelf.id],
    queryFn: ({ pageParam }) => invoke<BrowseResult>("home_shelf_page", { shelf: shelf.id, cursor: pageParam }),
    initialPageParam: null as string | null,
    getNextPageParam: (page, pages) => {
      if (pages.length >= 20) return undefined;
      const known = new Set([...shelf.cards, ...pages.slice(0, -1).flatMap((entry) => entry.cards)].map((card) => card.id));
      return page.cards.some((card) => !known.has(card.id)) ? page.next ?? undefined : undefined;
    },
    enabled: false,
  });
  const cards = useMemo(() => {
    const entries = new Map(shelf.cards.map((card) => [card.id, card]));
    for (const card of feed.data?.pages.flatMap((page) => page.cards) ?? []) {
      if (!entries.has(card.id)) entries.set(card.id, card);
    }
    return withoutTwins([...entries.values()]);
  }, [shelf.cards, feed.data]);
  const hasMore = shelf.paginated && (!feed.data || feed.hasNextPage || feed.isError);
  return <Shelf title={shelf.name} cards={cards} name={(card) => card.id} ahead={(card) => card.id} render={render} reduced={reduced}
    more={hasMore ? () => { void (feed.data ? feed.fetchNextPage() : feed.refetch()); } : undefined}
    fetching={feed.isFetching} error={feed.isError} />;
}

function progressText(entry: HomeProgress) {
  if (entry.episode != null) return `Season ${entry.season}, episode ${entry.episode}`;
  if (entry.remainingMinutes == null) return "In progress";
  const hours = Math.floor(entry.remainingMinutes / 60);
  return [hours ? `${hours}h` : "", `${entry.remainingMinutes % 60} min left`].filter(Boolean).join(" ");
}

/** Rows whose catalogs answered after Home was arranged join the end. */
function withLate(arranged: HomeShelf[] | undefined, shelves: HomeShelf[]) {
  if (!arranged?.length) return shelves;
  const known = new Set(arranged.map((shelf) => shelf.id));
  return [...arranged, ...shelves.filter((shelf) => !known.has(shelf.id))];
}

/** Enough to choose from, and not only what the first catalog had. */
function welcomeReady(cards: HomeCard[]) {
  return cards.length >= 24 && cards.some((card) => card.anime) && cards.some((card) => card.kind === "movie" && !card.anime);
}

/** Rows and titles stay where they are; new ones join the end. */
function keepPlaces(before: HomeShelf[], next: HomeShelf[]) {
  const inOrder = <T extends { id: string }>(items: T[], known: readonly { id: string }[]) => {
    const places = new Map(known.map((item, index) => [item.id, index]));
    const place = (id: string) => places.get(id) ?? places.size;
    return [...items].sort((a, b) => place(a.id) - place(b.id));
  };
  const rows = new Map(before.map((shelf) => [shelf.id, shelf]));
  return inOrder(next, before).map((shelf) => ({ ...shelf, cards: inOrder(shelf.cards, rows.get(shelf.id)?.cards ?? []) }));
}

/** A page of results over the current section, and what was open before it. */
type Results = { term: string; person?: PersonLink; before?: { results: Results | undefined; trail: Watching[] } };

/** How long one title stays at the top of Home. */
const FEATURE_MS = 14_000;
const FEATURES = 5;

export function Home() {
  const client = useQueryClient();
  const systemReducedMotion = useReducedMotion();
  const playback = usePlayback();
  const scroller = useRef<HTMLDivElement>(null);
  const searchField = useRef<HTMLInputElement>(null);
  const [section, setSection] = useState<Section>("Home");
  const [settingsFirst, setSettingsFirst] = useState<SectionName>();
  // What Enter in the search bar asked for, or the person chosen on a details page.
  const [searched, setSearched] = useState<Results>();
  const [message, setMessage] = useState("");
  // Details can lead to other details, and Back returns through them.
  const [trail, setTrail] = useState<Watching[]>([]);
  const watching = trail.at(-1);
  const [intro, setIntro] = useState<"playing" | "welcome" | "leaving" | "done">("playing");
  const [introGone, setIntroGone] = useState(false);
  const [welcoming, setWelcoming] = useState(false);
  const [wideArt, setWideArt] = useState(window.innerWidth * window.devicePixelRatio > 1920);
  const [stage, setStage] = useState<{ id: string; card: HomeCard; url: string; tone: ReturnType<typeof inspectArtwork> }>();
  const { scrollY } = useScroll({ container: scroller });
  const [logoFailed, setLogoFailed] = useState("");
  const heroOpacity = useTransform(scrollY, [0, 120], [1, 0]);
  const foldOpacity = useTransform(scrollY, [80, 240], [0, 1]);
  const sheetOpacity = useTransform(scrollY, [0, 240], [1, 0]);
  const [folded, setFolded] = useState(false);
  useEffect(() => scrollY.on("change", (offset) => setFolded(offset > 168)), [scrollY]);

  const cache = useQuery({
    queryKey: ["home", "saved"],
    queryFn: () => invoke<HomeSnapshot>("home_snapshot", { refresh: false }),
  });
  const startup = useQuery({
    queryKey: ["startupInfo"],
    queryFn: () => invoke<StartupInfo>("get_startup_info"),
  });
  const settings = useQuery({ queryKey: ["settings"], queryFn: () => invoke<SettingsView>("settings_view") });
  const reducedMotion = settings.data?.reduceMotion || (!settings.data?.fullMotion && systemReducedMotion);
  // For the style sheets, so they follow the choice in Settings too.
  useLayoutEffect(() => { document.documentElement.dataset.motion = reducedMotion ? "reduced" : "full"; }, [reducedMotion]);
  const refreshed = useRef(false);
  // The page shows what is saved at once; the network fills it in behind.
  const refresh = useQuery({
    queryKey: ["home-refresh"],
    enabled: cache.isSuccess && !cache.data.sample,
    queryFn: async () => {
      const retry = refreshed.current;
      refreshed.current = true;
      const fresh = await invoke<HomeSnapshot>("home_snapshot", { refresh: true, retry });
      client.setQueryData(["home", "saved"], fresh);
      void client.invalidateQueries({ queryKey: ["home-personal"] });
      if (client.getQueryData<Welcome>(["welcome"])?.due) void client.invalidateQueries({ queryKey: ["welcome"] });
      return fresh.refreshFailed;
    },
  });
  const data = cache.data;
  const personal = useQuery({
    queryKey: ["home-personal"],
    enabled: cache.isSuccess && !data?.sample,
    queryFn: () => invoke<HomeArrangement>("home_personal", { draft: null }),
    placeholderData: (previous) => previous,
  });
  // New here? Asked once per start; the answer is remembered with the library.
  const welcome = useQuery({ queryKey: ["welcome"], queryFn: () => invoke<Welcome>("welcome") });
  const settled = !welcome.isPending && (!!data?.sample || personal.isSuccess || personal.isError);
  // Rows may still be arriving when the viewer starts to look around. From then
  // on a title keeps its place, and new ones join the end of their row.
  const shown = useRef<HomeShelf[]>([]);
  const shelves = useMemo(() => {
    const next = withLate(personal.data?.shelves, data?.shelves ?? []);
    shown.current = (scroller.current?.scrollTop ?? 0) > 40 ? keepPlaces(shown.current, next) : next;
    return shown.current;
  }, [data?.shelves, personal.data]);
  // A title whose picture cannot be shown gives its place to the next one.
  const [artless, setArtless] = useState<ReadonlySet<string>>(new Set());
  const features = useMemo(() => {
    const chosen = personal.data?.featured.length ? personal.data.featured
      : [...data?.featured ?? [], ...data?.shelves[0]?.cards.slice(0, 12) ?? []];
    // One season stands for the whole show.
    const stem = (card: HomeCard) => card.title.toLowerCase().slice(0, 14);
    const once = chosen.filter((card, index) => chosen.findIndex((other) => stem(other) === stem(card)) === index);
    return withoutTwins(once.filter((card) => card.hasBackdrop && !card.upcoming && !artless.has(card.id))).slice(0, FEATURES);
  }, [data, personal.data, artless]);
  // The title on show stays when the list around it changes.
  const [turn, setTurn] = useState<string>();
  const choosing = intro === "welcome" || !!welcome.data?.due;
  const coming = features.find((card) => card.id === turn)
    ?? (!choosing && stage?.id === turn ? stage?.card : undefined)
    ?? features[0] ?? data?.featured[0] ?? data?.shelves[0]?.cards[0];
  useEffect(() => { if (settled && !choosing && coming && turn !== coming.id) setTurn(coming.id); }, [coming?.id, settled, choosing]);
  // Name and picture change together, once the picture has arrived.
  const active = stage ? features.find((card) => card.id === stage.id) ?? stage.card : coming;
  const canPlay = !!startup.data?.mpvAvailable;
  const engineWarning = startup.data?.mpvAvailable === false
    ? startup.data.mpvUnavailableReason ?? "The playback engine is unavailable."
    : undefined;
  const savedMutation = useMutation({
    mutationFn: (card: HomeCard) => invoke("home_set_saved", { id: card.id, saved: !card.saved }),
    onSuccess: (_, card) => {
      const saved = !card.saved;
      const apply = (entry: HomeCard) => entry.id === card.id ? { ...entry, saved } : entry;
      void client.invalidateQueries({ queryKey: ["library"] });
      client.setQueriesData<HomeSnapshot>({ queryKey: ["home"] }, (value) => value && ({
        ...value,
        featured: value.featured.map(apply),
        continueWatching: value.continueWatching.map((entry) => ({ ...entry, card: apply(entry.card) })),
        shelves: value.shelves.map((shelf) => ({ ...shelf, cards: shelf.cards.map(apply) })),
      }));
      setStage((shown) => shown?.id === card.id ? { ...shown, card: apply(shown.card) } : shown);
      client.setQueryData<HomeArrangement>(["home-personal"], (value) => value && ({
        featured: value.featured.map(apply),
        shelves: value.shelves.map((shelf) => ({ ...shelf, cards: shelf.cards.map(apply) })),
      }));
    },
    onError: (error) => setMessage(String(error)),
  });
  // Watching changes Continue Watching and the suggestions. They are brought up
  // to date once the player closes, never while someone is browsing.
  const progressed = useRef(false);
  const playing = !!playback.request;
  useEffect(() => {
    const update = () => {
      if (usePlayback.getState().request) { progressed.current = true; return; }
      progressed.current = false;
      for (const key of ["home", "home-personal", "library", "watch-details"]) void client.invalidateQueries({ queryKey: [key] });
    };
    if (!playing && progressed.current) update();
    const progress = listen("watch-progress-changed", update);
    const filled = listen<HomeSnapshot>("home-progress", ({ payload }) => {
      client.setQueryData(["home", "saved"], payload);
      if ((scroller.current?.scrollTop ?? 0) <= 40) void client.invalidateQueries({ queryKey: ["home-personal"] });
      if (client.getQueryData<Welcome>(["welcome"])?.due) void client.invalidateQueries({ queryKey: ["welcome"] });
    });
    return () => { for (const listener of [progress, filled]) void listener.then((remove) => remove()); };
  }, [client, playing]);
  useEffect(() => {
    const unlisten = listen("extensions-changed", () => {
      for (const key of ["extensions", "home", "home-refresh", "home-personal", "home-shelf", "browse", "search", "trailer", "welcome"]) {
        void client.invalidateQueries({ queryKey: [key] });
      }
    });
    return () => { void unlisten.then((remove) => remove()); };
  }, [client]);
  useEffect(() => {
    const resize = () => setWideArt(window.innerWidth * window.devicePixelRatio > 1920);
    const focus = (event: KeyboardEvent) => {
      if (document.querySelector('[role="dialog"], [role="menu"]')) return;
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        searchField.current?.focus();
        return;
      }
      if (event.ctrlKey || event.metaKey || event.altKey || event.shiftKey ||
        (event.target instanceof HTMLElement && event.target.closest("input, select, textarea, [contenteditable]"))) return;
      if (/^[1-9]$/.test(event.key)) {
        const target = sectionNames[Number(event.key) - 1];
        if (target) switchSection(target);
      }
    };
    window.addEventListener("resize", resize);
    window.addEventListener("keydown", focus);
    return () => {
      window.removeEventListener("resize", resize);
      window.removeEventListener("keydown", focus);
    };
  }, []);

  // Home changes its picture while it is at rest: not during the intro, not
  // while something is open, and never for someone who asked for less motion.
  const [resting, setResting] = useState(true);
  const turning = section === "Home" && !searched && !folded && !watching && !playing && !reducedMotion && intro === "done" && resting && features.length > 1;
  const upNext = features[(features.findIndex((card) => card.id === active?.id) + 1) % Math.max(1, features.length)];
  useEffect(() => {
    if (!turning || !upNext) return;
    const early = window.setTimeout(() => prepareNow(upNext), FEATURE_MS - 5000);
    const timer = window.setTimeout(() => { if (!document.hidden) setTurn(upNext.id); }, FEATURE_MS);
    return () => { window.clearTimeout(early); window.clearTimeout(timer); };
  }, [turning, upNext?.id, active?.id]);
  const bare = useNoExtensions() && !data?.sample;
  const introReady = welcome.data?.due ? welcomeReady(welcome.data.cards) : (bare && settled) || cache.isError || (cache.isSuccess && settled && !!active && (!coming?.hasBackdrop || stage?.id === coming.id));

  // Movies, TV Shows and Anime are the likely next stops.
  useEffect(() => {
    if (intro !== "done" || !cache.isSuccess || cache.data.sample) return;
    const timer = window.setTimeout(() => void prepareCatalogs(client), 600);
    return () => window.clearTimeout(timer);
  }, [intro, cache.isSuccess]);

  const art = coming && coming.hasBackdrop
    ? artworkUrl(coming, wideArt ? "stage-wide" : "stage") : undefined;
  const activeId = active?.id;
  useEffect(() => {
    if (!art || !coming) {
      setStage(undefined);
      return;
    }
    let cancelled = false;
    const picture = new Image();
    picture.crossOrigin = "anonymous";
    picture.onload = () => {
      if (cancelled) return;
      const tone = inspectArtwork(picture);
      setStage({ id: coming.id, card: coming, url: art, tone });
    };
    picture.onerror = () => { if (!cancelled) setArtless((known) => new Set(known).add(coming.id)); };
    picture.src = art;
    return () => { cancelled = true; };
  }, [coming?.id, art]);

  const all = useMemo(() => {
    const known = new Map<string, HomeCard>();
    for (const card of [
      ...(data?.featured ?? []),
      ...(data?.continueWatching.map((item) => item.card) ?? []),
      ...(data?.shelves.flatMap((shelf) => shelf.cards) ?? []),
    ]) known.set(card.id, card);
    return [...known.values()];
  }, [data]);
  const isHome = section === "Home" && !searched;
  const featuredCatalog = !searched && (section === "Movies" || section === "TV Shows" || section === "Anime");
  const sample = data?.sample ? all : undefined;
  const progress = data?.continueWatching.find((entry) => entry.card.id === active?.id);
  const room = isHome ? stage?.tone.room ?? "var(--bg-canvas)" : "var(--bg-canvas)";

  function switchSection(next: Section, settingsSection?: SectionName) {
    setSection(next);
    setSettingsFirst(settingsSection);
    setSearched(undefined);
    searchField.current?.blur();
    setMessage("");
    scroller.current?.scrollTo({ top: 0 });
  }

  const addExtensions = () => switchSection("Settings", "Extensions");

  function showAll(term: string) {
    setSearched({ term });
    setMessage("");
    scroller.current?.scrollTo({ top: 0 });
  }

  function openPerson(person: PersonLink) {
    setSearched({ term: person.name, person, before: { results: searched, trail } });
    setTrail([]);
    scroller.current?.scrollTo({ top: 0 });
  }

  function leaveResults() {
    if (!searched?.before) { switchSection(section); return; }
    setTrail(searched.before.trail);
    setSearched(searched.before.results);
  }

  function openCard(card: HomeCard, item?: HomeProgress) {
    const element = document.activeElement;
    const origin = element instanceof HTMLButtonElement && element.getAttribute("aria-label")?.startsWith(card.title)
      ? element.closest<HTMLElement>("[data-card]") ?? element : null;
    setTrail((before) => [...before.slice(-7), {
      card, ...(origin ? { origin } : {}),
      ...(item?.season != null && item.episode != null
        ? { episode: { season: item.season, episode: item.episode } } : {}),
    }]);
  }

  const start = (card: HomeCard, item?: HomeProgress) => playback.start({
    card, episode: item?.season != null && item.episode != null ? { season: item.season, episode: item.episode } : undefined,
  });
  function play() {
    setMessage("");
    if (active) start(active, progress);
  }
  const heroDetails = useQuery({
    queryKey: ["watch-details", activeId],
    enabled: isHome && !!activeId && !data?.sample,
    staleTime: 10 * 60_000,
    queryFn: () => invoke<WatchDetails>("watch_details", { id: activeId }),
  });
  const heroLogo = !!active && !!heroDetails.data?.hasLogo && logoFailed !== active.id;

  const posterCard = (card: HomeCard) => <PosterCard card={card} open={openCard} />;
  const progressCard = (entry: HomeProgress) => <div className={styles.progressCard}>
    <button className={styles.landscape} disabled={!canPlay} onClick={() => start(entry.card, entry)}
      aria-label={`Resume ${entry.card.title}, ${progressText(entry)}`}>
      <Landscape card={entry.card} />
      <span className={styles.progressTrack}><span style={{ width: `${entry.fraction * 100}%` }} /></span>
      <span className={styles.cardPlay}><Play size={19} fill="currentColor" /></span>
    </button>
    <button className={styles.cardText} onClick={() => openCard(entry.card, entry)} aria-label={`${entry.card.title}, details`}>
      <span className={styles.cardTitle}>{entry.card.title}</span>
      <span className={styles.cardDetail}>{progressText(entry)}</span>
    </button>
  </div>;

  return (<>
    <div className={styles.home} inert={!!playback.request} data-covered={playback.uncovered} data-compact={settings.data?.compactSidebar} data-reduced={!!reducedMotion} data-intro={intro}
      style={{ "--room": room } as CSSProperties}>
      <div className={styles.page} inert={!!watching || intro === "welcome"} data-page>
      {isHome && <div className={styles.stage} aria-hidden="true">
        <AnimatePresence initial={false}>
          {stage && (
            <motion.div className={styles.stageLayer} key={stage.url}
              initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }}
              transition={{ duration: reducedMotion ? 0 : .9, ease: "easeInOut" }}
            >
              <div className={styles.stageArt}
                style={{ "--stage": `url("${stage.url}")`, "--left-scrim": stage.tone.leftScrim,
                  "--top-scrim": stage.tone.topScrim } as CSSProperties}>
                {!reducedMotion && <motion.div className={styles.roomLight} style={{ opacity: foldOpacity }} />}
              </div>
            </motion.div>
          )}
        </AnimatePresence>
      </div>}
      <NavigationRail section={section} away={!!searched} navigate={switchSection} reduced={!!reducedMotion} />
      <header className={styles.header}>
        <SearchPalette field={searchField} sample={sample} open={openCard} showAll={showAll} reduced={!!reducedMotion} />
      </header>
      <div className={styles.mark} data-mark><Brand mark /></div>
      {isHome && active && !reducedMotion && (
        <motion.div className={styles.folded} style={{ "--glass-opacity": foldOpacity } as MotionStyle} inert={!folded} aria-hidden={!folded}>
          <Glass calm />
          <Landscape card={active} />
          <span>{active.title}</span>
          <button disabled={!canPlay} onClick={play} aria-label={progress ? "Resume" : "Play"}>
            <Play size={17} fill="currentColor" />
          </button>
        </motion.div>
      )}
      <div className={styles.scroller} ref={scroller} data-page-scroller>
        {isHome ? <><section className={styles.hero} aria-label="Featured"
          onPointerEnter={(event) => { if (event.target instanceof Element && event.target.closest("button")) setResting(false); }}
          onPointerOver={(event) => setResting(!(event.target instanceof Element && event.target.closest("button")))}
          onPointerLeave={() => setResting(true)} onFocus={() => setResting(false)} onBlur={() => setResting(true)}>
          {active ? (
            <>
              <motion.div className={styles.heroCopy} style={{ opacity: reducedMotion ? 1 : heroOpacity }} inert={!reducedMotion && folded}>
                <motion.div key={active.id} initial={intro === "playing" || reducedMotion ? false : { opacity: 0, y: 12 }}
                  animate={{ opacity: 1, y: 0 }} transition={{ duration: reducedMotion ? 0 : .7, ease: [.22, 1, .36, 1] }}>
                {heroLogo ? <h1 className={styles.heroLogo}><img src={artworkUrl(active, "logo")} alt={active.title}
                    onError={() => setLogoFailed(active.id)} /></h1>
                  : <h1 dir="auto" className={active.title.length > 20 ? styles.longTitle : undefined}>{active.title}</h1>}
                <p className={styles.facts}>{[active.year, active.genres.slice(0, 2).join(", "), active.runtimeMinutes
                  ? `${Math.floor(active.runtimeMinutes / 60)}h ${active.runtimeMinutes % 60}m` : ""].filter(Boolean).join(" · ")}</p>
                {active.description && <p className={styles.synopsis} dir="auto">{active.description}</p>}
                <div className={styles.actions}>
                  <button className={styles.primary} onClick={play} disabled={!canPlay}>
                    <Play size={18} fill="currentColor" /> {progress ? "Resume" : "Play"}
                  </button>
                  <button className={styles.add} disabled={savedMutation.isPending || (!data?.sample && !data?.profileName)}
                    aria-label={active.saved ? "Remove from library" : "Add to library"}
                    aria-pressed={active.saved} onClick={() => { setMessage(""); savedMutation.mutate(active); }}>
                    <Glass />{active.saved ? <Check size={20} /> : <Plus size={20} />}
                  </button>
                  <button className={styles.add} aria-label={`About ${active.title}`} title="Details" onClick={() => openCard(active)}>
                    <Glass /><Info size={20} /></button>
                </div>
                </motion.div>
                {features.length > 1 && <div className={styles.turns} role="group" aria-label="Featured titles">
                  {features.map((card) => <button key={card.id} type="button" aria-label={card.title} aria-current={card.id === active.id || undefined}
                    onClick={() => setTurn(card.id)} />)}
                </div>}
              </motion.div>
            </>
          ) : <div className={styles.heroCopy}><h1>{bare ? "Welcome." : "Lighthouse"}</h1>
            {bare && <><p className={styles.synopsis}>{addExtensionsNote}</p>
              <div className={styles.actions}><button className={styles.primary} onClick={addExtensions}><Plus size={19} /> Add extensions</button></div></>}</div>}
        </section>
        <main className={styles.sheet}>
          <motion.div className={styles.sheetSurface} hidden={bare} aria-hidden="true" style={{ opacity: reducedMotion ? 1 : sheetOpacity }} />
          {engineWarning && <p className={styles.status} role="alert">{engineWarning}</p>}
          {message && <p className={styles.status} role="alert">{message}</p>}
          {!!data?.continueWatching.length &&
            <Shelf title="Continue Watching" landscape cards={data.continueWatching} ahead={(entry) => entry.card.id} reduced={!!reducedMotion}
              name={(entry) => `${entry.card.id}:${entry.season}:${entry.episode}`} render={progressCard} />}
          {shelves.map((shelf) =>
            <CatalogShelf key={shelf.id} shelf={shelf} render={posterCard} reduced={!!reducedMotion} />)}
          {(cache.isError || refresh.isError || data?.refreshFailed) &&
            <p className={styles.status} role="status">{shelves.length ? "Some catalogs did not answer, so their saved titles are shown." : "Home could not be loaded."}{" "}
              <button onClick={() => cache.isError ? cache.refetch() : refresh.refetch()}>Retry</button>
            </p>}
          {isHome && !active && !bare && !cache.isError &&
            <p className={styles.status}>{cache.isPending || refresh.isFetching ? "Loading Home…" :
              "No titles are available yet."}</p>}
        </main></> : <div className={featuredCatalog || searched ? styles.catalogSheet : styles.workspaceSheet} key={searched ? `search ${searched.term} ${searched.person?.title ?? ""}` : section}>
          {message && <p className={workspace.error} role="alert">{message}</p>}
          {searched && <SearchPage term={searched.term} person={searched.person} sample={sample} open={openCard} pageScroll={scroller}
            back={{ to: searched.before?.trail.at(-1)?.card.title ?? section, go: leaveResults }} />}
          {featuredCatalog &&
            <BrowsePage section={section} addExtensions={bare ? addExtensions : undefined} sample={sample} open={openCard} pageScroll={scroller} reduced={!!reducedMotion} />}
          {!searched && section === "Library" && <LibraryPage sample={sample} open={openCard} />}
          {!searched && section === "Settings" && <SettingsPage first={settingsFirst} settings={settings.data} error={settings.error} startOver={() => {
            void client.invalidateQueries({ queryKey: ["welcome"] }).then(() => { switchSection("Home"); setTurn(undefined); setIntro("welcome"); });
          }} />}
        </div>}
      </div>
      </div>
      {watching && <Details key={watching.card.id} watching={watching} reduced={!!reducedMotion} canPlay={canPlay} engineWarning={engineWarning}
        open={openCard} openPerson={openPerson} close={() => setTrail((before) => before.slice(0, -1))} />}
      {(intro === "welcome" || welcoming) && <WelcomePage cards={welcome.data?.cards ?? []} reduced={!!reducedMotion} ready={!!stage && stage.id === coming?.id}
        leaving={() => { setWelcoming(true); setIntro("leaving"); window.setTimeout(() => setIntro("done"), 1000); }}
        done={() => { setWelcoming(false); client.setQueryData<Welcome>(["welcome"], { due: false, cards: [] }); }} />}
      {!introGone && <Intro ready={introReady} reduced={!!reducedMotion} leaving={() => setIntro(welcome.data?.due ? "welcome" : "leaving")}
        done={() => { if (!welcome.data?.due) setIntro("done"); setIntroGone(true); }} />}
      <WindowControls />
    </div>
    {playback.request && <Player request={playback.request} reduced={!!reducedMotion} />}
  </>);
}
