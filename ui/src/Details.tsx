import { Fragment, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { CSSProperties } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeft, Check, CircleCheck, Eye, Play, Plus, Star } from "lucide-react";

import { prepareNow } from "./ahead";
import { Glass } from "./glass";
import { GlassSelect } from "./GlassSelect";
import { artworkUrl } from "./homeArtwork";
import { usePlayback } from "./player/playback";
import { PosterCard } from "./PosterCard";
import { Shelf } from "./Shelf";
import type { PersonLink } from "./person";
import { EpisodeStill, useSpoilers } from "./EpisodeStill";
import type { HomeCard } from "./types/generated/HomeCard";
import type { LibrarySnapshot } from "./types/generated/LibrarySnapshot";
import type { WatchDetails } from "./types/generated/WatchDetails";
import type { WatchEpisode } from "./types/generated/WatchEpisode";
import styles from "./Details.module.css";

export type Watching = { card: HomeCard; episode?: { season: number; episode: number } | undefined; origin?: HTMLElement | undefined };

const minutes = (total: number) => total >= 60 ? `${Math.floor(total / 60)}h ${total % 60 ? `${total % 60}m` : ""}`.trim() : `${total} min`;
/** Time for the page to settle before anything that is not on screen is requested. */
const SETTLED_MS = 200;
const seasonName = (season: number) => season === 0 ? "Specials" : `Season ${season}`;
function day(date: string | null) {
  const value = date ? new Date(date) : undefined;
  return value && !Number.isNaN(value.getTime())
    ? value.toLocaleDateString("en", { year: "numeric", month: "short", day: "numeric", timeZone: "UTC" }) : undefined;
}

export function Details({ watching, open, openPerson, close, canPlay, engineWarning, reduced }: {
  watching: Watching; open: (card: HomeCard) => void; openPerson: (person: PersonLink) => void; close: () => void; canPlay: boolean; engineWarning: string | undefined; reduced: boolean;
}) {
  const { card, origin } = watching;
  const client = useQueryClient();
  const startPlayback = usePlayback((state) => state.start);
  const panel = useRef<HTMLDivElement>(null);
  const opening = useRef<Animation>(null);
  const [chosenSeason, setSeason] = useState(watching.episode?.season);
  const [saved, setSaved] = useState(card.saved);
  const [artFailed, setArtFailed] = useState(false);
  const [logoFailed, setLogoFailed] = useState(false);

  /** Where the card is now, as a window onto this page. */
  function cardWindow() {
    const page = panel.current?.getBoundingClientRect();
    const from = origin?.isConnected ? origin.getBoundingClientRect() : undefined;
    if (!page || !from?.width || from.bottom < 0 || from.top > page.height) return undefined;
    const side = (value: number) => `${Math.max(0, value)}px`;
    return `inset(${side(from.top)} ${side(page.width - from.right)} ${side(page.height - from.bottom)} ${side(from.left)} round 14px)`;
  }
  useLayoutEffect(() => {
    const from = cardWindow();
    if (!reduced) {
      opening.current = panel.current?.animate(from
        ? [{ clipPath: from }, { clipPath: "inset(0 0 0 0 round 0px)" }]
        : [{ opacity: 0, transform: "scale(1.02)" }, { opacity: 1, transform: "none" }],
      { duration: from ? 460 : 220, easing: "cubic-bezier(.22,1,.36,1)" }) ?? null;
    }
    panel.current?.focus({ preventScroll: true });
    return () => opening.current?.cancel();
  }, []);
  const leaving = useRef(false);
  function dismiss() {
    if (leaving.current) return;
    leaving.current = true;
    const to = cardWindow();
    const page = panel.current;
    const done = () => { close(); if (origin?.isConnected) requestAnimationFrame(() => origin.focus({ preventScroll: true })); };
    if (reduced || !page) { done(); return; }
    const now = getComputedStyle(page).clipPath;
    opening.current?.cancel();
    opening.current = page.animate(to
      ? [{ clipPath: now === "none" ? "inset(0 0 0 0 round 0px)" : now }, { clipPath: to }]
      : [{ opacity: 1 }, { opacity: 0 }], { duration: to ? 300 : 160, easing: "cubic-bezier(.4,0,.1,1)", fill: "forwards" });
    void opening.current.finished.then(done).catch(() => {});
  }
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || usePlayback.getState().request || document.querySelector('[role="menu"]')) return;
      event.preventDefault();
      dismiss();
    };
    // Before an open menu hears it, so that Escape closes one thing at a time.
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  });

  const details = useQuery({
    queryKey: ["watch-details", card.id],
    queryFn: () => invoke<WatchDetails>("watch_details", { id: card.id }),
    staleTime: 10 * 60_000,
  });
  const library = useQuery({
    queryKey: ["library", "snapshot"],
    queryFn: () => invoke<LibrarySnapshot>("library_snapshot"),
  });
  const refresh = (...keys: string[]) => keys.forEach((key) => void client.invalidateQueries({ queryKey: [key] }));
  const save = useMutation({
    mutationFn: (value: boolean) => invoke("home_set_saved", { id: card.id, saved: value }),
    onSuccess: (_, value) => { setSaved(value); refresh("home", "browse", "search", "library"); },
  });
  const mark = useMutation({
    mutationFn: (change: { season?: number; episode?: number; watched: boolean }) =>
      invoke("library_mark_watched", { card: card.id, season: null, episode: null, ...change }),
    onSuccess: () => refresh("home", "library", "watch-details"),
  });
  const collect = useMutation({
    mutationFn: (collection: string) => invoke("library_collection_member", { collection, card: card.id, add: true }),
    onSuccess: () => refresh("library"),
  });

  const [settled, setSettled] = useState(false);
  useEffect(() => {
    prepareNow(card);
    const timer = window.setTimeout(() => setSettled(true), SETTLED_MS);
    return () => window.clearTimeout(timer);
  }, []);
  const related = useQuery({
    queryKey: ["related", card.id],
    enabled: settled && !details.isPending,
    queryFn: () => invoke<HomeCard[]>("title_related", { id: card.id }),
    staleTime: 10 * 60_000,
  }).data ?? [];

  const data = details.data;
  const series = card.kind === "series";
  const episodes = data?.episodes ?? [];
  const seasons = [...new Set(episodes.map((item) => item.season))].sort((a, b) => (a || 999) - (b || 999));
  const season = chosenSeason ?? data?.next?.season ?? seasons[0];
  const listed = episodes.filter((item) => item.season === season);
  const title = data?.title ?? card.title;
  const description = data?.description ?? card.description;
  const runtime = data?.runtimeMinutes ?? card.runtimeMinutes;
  const rating = data?.rating ?? card.rating;
  const genres = data?.genres.length ? data.genres : card.genres;
  const watched = library.data?.watched.includes(card.id) ?? false;
  const next = data?.next?.season != null && data.next.episode != null
    ? { season: data.next.season, episode: data.next.episode } : watching.episode;
  // Finding sources is most of the wait after Play, so it starts here.
  const ready = settled && canPlay && !card.upcoming && !details.isPending && (!series || !!next);
  useEffect(() => {
    if (ready) void invoke("watch_sources", { id: card.id, prepare: true,
      season: series ? next?.season ?? null : null, episode: series ? next?.episode ?? null : null }).catch(() => {});
  }, [ready, next?.season, next?.episode]);
  const resuming = data?.next ? data.next.resuming : !!watching.episode;
  const playLabel = `${resuming ? "Resume" : "Play"}${series && next ? ` S${next.season} E${next.episode}` : ""}`;
  const art = card.hasBackdrop && !artFailed;
  const failure = save.error ?? mark.error ?? collect.error;
  const collections = library.data?.collections.filter((item) => !item.smart) ?? [];
  const facts = [data?.year ?? card.year, runtime ? minutes(runtime) : undefined, data?.ageRating,
    seasons.filter(Boolean).length ? `${seasons.filter(Boolean).length} ${seasons.filter(Boolean).length === 1 ? "season" : "seasons"}` : undefined,
    genres.slice(0, 3).join(", ")].filter(Boolean);

  const people = (names: string[]) => names.map((name, index) => <Fragment key={name}><span className={styles.whole}>
    <button type="button" className={styles.person} title={`Films and shows with ${name}`}
      onClick={() => openPerson({ name, title: card.id })}>{name}</button>{index < names.length - 1 && ","}</span>{" "}</Fragment>);

  return <div ref={panel} className={styles.page} role="dialog" aria-label={title} tabIndex={-1} data-art={art} data-series={series}>
    <div className={styles.art} aria-hidden="true">
      {/* The card already loaded this one. It holds the place until the large picture is decoded. */}
      {art && <img src={artworkUrl(card, "landscape-2x")} alt="" crossOrigin="anonymous" />}
      {art ? <img className={styles.sharp} src={artworkUrl(card, "stage")} alt="" crossOrigin="anonymous" fetchPriority="high" decoding="async"
        ref={(image) => { if (image?.complete && image.naturalWidth) image.dataset.loaded = ""; }}
        onLoad={(event) => { event.currentTarget.dataset.loaded = ""; }}
        srcSet={`${artworkUrl(card, "stage")} 1920w, ${artworkUrl(card, "stage-wide")} 2560w`}
        sizes="100vw" onError={() => setArtFailed(true)} />
        : card.hasPoster && <img className={styles.blurred} src={artworkUrl(card, "poster")} alt="" onError={(event) => { event.currentTarget.hidden = true; }} />}
    </div>
    <button type="button" className={styles.back} aria-label="Back" title="Back" onClick={dismiss}><Glass /><ArrowLeft size={20} /></button>
    <div className={styles.body}>
      <section className={styles.intro}>
        {!art && card.hasPoster && <img className={styles.poster} src={artworkUrl(card, "poster-2x")} alt=""
          onError={(event) => { event.currentTarget.hidden = true; }} />}
        <div className={styles.copy}>
          {data?.hasLogo && !logoFailed
            ? <h1 className={styles.logo}><img src={artworkUrl(card, "logo")} alt={title} onError={() => setLogoFailed(true)} /></h1>
            : <h1 className={styles.title} data-long={title.length > 26} dir="auto">{title}</h1>}
          <p className={styles.facts}>
            {!!rating && <span className={styles.rating} aria-label={`Rated ${rating.toFixed(1)} out of 10`}><Star size={14} fill="currentColor" />{rating.toFixed(1)}</span>}
            {facts.map((fact) => <span key={String(fact)}>{fact}</span>)}
          </p>
          {description && <Description text={description} />}
          <div className={styles.actions}>
            {card.upcoming ? <span className={styles.soon}>{day(card.released) ? `Coming ${day(card.released)}` : "Coming soon"}</span>
              : <button type="button" className={styles.play} disabled={!canPlay || (series && !next)}
                  onClick={() => startPlayback({ card, episode: series ? next : undefined })}>
                  <Play size={18} fill="currentColor" />{playLabel}</button>}
            <button type="button" className={styles.action} aria-pressed={saved} disabled={save.isPending} onClick={() => save.mutate(!saved)}>
              <Glass calm />{saved ? <Check size={18} /> : <Plus size={18} />}My List</button>
            {!series && !card.upcoming && <button type="button" className={styles.action} aria-pressed={watched} disabled={mark.isPending || library.isPending}
              onClick={() => mark.mutate({ watched: !watched })}><Glass calm /><CircleCheck size={18} />{watched ? "Watched" : "Mark watched"}</button>}
            {collections.length > 0 && <GlassSelect label="Collection" value="" placeholder={collect.isSuccess ? "Added to collection" : "Add to collection"}
              options={collections.map((item) => [item.id, item.name] as const)} onChange={(id) => collect.mutate(id)} />}
          </div>
          {!series && data?.next?.remainingMinutes != null && resuming && <p className={styles.quiet}>{minutes(data.next.remainingMinutes)} left</p>}
          {engineWarning && <p role="alert" className={styles.error}>{engineWarning}</p>}
          {failure && <p role="alert" className={styles.error}>{String(failure)}</p>}
        </div>
        {(!!data?.cast.length || !!data?.directors.length) && <dl className={styles.people}>
          {!!data.directors.length && <div><dt>{series ? "Created by" : "Directed by"}</dt><dd>{people(data.directors.slice(0, 2))}</dd></div>}
          {!!data.cast.length && <div><dt>Starring</dt><dd>{people(data.cast.slice(0, 4))}</dd></div>}
        </dl>}
      </section>
      {series && <section className={styles.episodes} aria-label="Episodes">
        <header><h2>Episodes</h2>
          {seasons.length > 1 && season !== undefined && <GlassSelect label="Season" value={String(season)} onChange={(value) => setSeason(Number(value))}
            options={seasons.map((number) => [String(number), seasonName(number),
              `${episodes.filter((item) => item.season === number).length} episodes`] as const)} />}
          {seasons.length === 1 && season !== undefined && <span className={styles.quiet}>{seasonName(season)}</span>}</header>
        {details.isPending && <p role="status" className={styles.quiet}>Loading episodes</p>}
        {(details.isError || (!details.isPending && !episodes.length)) && <p role="status" className={styles.quiet}>
          {data?.episodesError ?? "The episode list could not be loaded."}{" "}
          <button type="button" className={styles.link} onClick={() => void details.refetch()}>Try again</button></p>}
        <ol>{listed.map((item) => <Episode key={`${item.season}:${item.episode}`} card={card} item={item} canPlay={canPlay}
          play={() => startPlayback({ card, episode: { season: item.season, episode: item.episode } })}
          mark={() => mark.mutate({ season: item.season, episode: item.episode, watched: !item.watched })} />)}</ol>
      </section>}
      {related.length > 4 && <div className={styles.related}><Shelf title="More Like This" cards={related} name={(item) => item.id}
        ahead={(item) => item.id} reduced={reduced} render={(item) => <PosterCard card={item} open={open} />} /></div>}
    </div>
  </div>;
}

function Description({ text }: { text: string }) {
  const [open, setOpen] = useState(false);
  const [long, setLong] = useState(false);
  const body = useRef<HTMLParagraphElement>(null);
  useLayoutEffect(() => {
    const element = body.current;
    if (!element) return;
    const measure = () => { if (!open) setLong(element.scrollHeight > element.clientHeight + 2); };
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    measure();
    return () => observer.disconnect();
  }, [text, open]);
  return <div className={styles.description}>
    <p ref={body} data-open={open} dir="auto">{text}</p>
    {(long || open) && <button type="button" className={styles.link} aria-expanded={open} onClick={() => setOpen(!open)}>{open ? "Show less" : "Read more"}</button>}
  </div>;
}

function Episode({ card, item, play, mark, canPlay }: {
  card: HomeCard; item: WatchEpisode; play: () => void; mark: () => void; canPlay: boolean;
}) {
  const spoilers = useSpoilers(card, item);
  const facts = [day(item.airDate), item.runtimeMinutes ? minutes(item.runtimeMinutes) : undefined].filter(Boolean).join(" · ");
  return <li className={styles.episode} data-unavailable={!!item.unavailable}>
    <div className={styles.frame}><button type="button" className={styles.still} disabled={!canPlay || !!item.unavailable} onClick={play}
      aria-label={`Play episode ${item.episode}, ${item.title}`}>
      <EpisodeStill card={card} item={item} hidden={spoilers.hidden} />
      <span className={styles.hover}><Play size={20} fill="currentColor" /></span>
      {item.fraction > 0 && !item.watched && <i style={{ "--done": `${item.fraction * 100}%` } as CSSProperties} />}
    </button>
    {spoilers.hidden && <button type="button" className={styles.reveal} onClick={spoilers.reveal} title="Show picture"
      aria-label={`Show the picture of episode ${item.episode}`}><Eye size={15} /></button>}</div>
    <div className={styles.about}>
      <h3 dir="auto">{item.episode}. {item.title}</h3>
      {(item.unavailable || facts) && <p className={styles.quiet}>{item.unavailable ?? facts}</p>}
      {item.description && <p className={styles.story} dir="auto">{item.description}</p>}
    </div>
    {!item.unavailable && <button type="button" className={styles.mark} aria-pressed={item.watched} onClick={mark}
      title={item.watched ? "Mark as unwatched" : "Mark as watched"} aria-label={`${item.watched ? "Mark as unwatched" : "Mark as watched"}, episode ${item.episode}`}>
      <CircleCheck size={21} strokeWidth={item.watched ? 2.2 : 1.6} /></button>}
  </li>;
}
