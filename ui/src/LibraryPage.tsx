import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { HomeCard } from "./types/generated/HomeCard";
import type { HomeProgress } from "./types/generated/HomeProgress";
import type { LibrarySnapshot } from "./types/generated/LibrarySnapshot";
import { CatalogGrid } from "./CatalogGrid";
import { GlassSelect } from "./GlassSelect";
import { usePlayback } from "./player/playback";
import { ConfirmDialog } from "./ConfirmDialog";
import styles from "./Workspace.module.css";

const tabs = ["All", "Movies", "Series", "My List", "Watched", "Unfinished", "Continue watching", "Collections", "History", "Statistics"] as const;
type Tab = typeof tabs[number];

export function LibraryPage({ sample, open }: {
  sample?: HomeCard[] | undefined;
  open: (card: HomeCard, progress?: HomeProgress) => void;
}) {
  const client = useQueryClient();
  const [localPath, setLocalPath] = useState("");
  const play = usePlayback((state) => state.start);
  const [tab, setTab] = useState<Tab>("All");
  const [collection, setCollection] = useState("");
  const [name, setName] = useState("");
  const [genre, setGenre] = useState("");
  const [smart, setSmart] = useState(false);
  const [confirm, setConfirm] = useState<"history" | "collection">();
  const [dismissed, setDismissed] = useState<HomeProgress>();
  const [notice, setNotice] = useState("");
  const snapshot = useQuery({ queryKey: ["library", "snapshot"], queryFn: () => invoke<LibrarySnapshot>("library_snapshot") });
  const members = useQuery({
    queryKey: ["library", "collection", collection],
    enabled: tab === "Collections" && !!collection,
    queryFn: () => invoke<HomeCard[]>("library_collection", { id: collection }),
  });
  const mutation = useMutation({
    mutationFn: ({ command, args }: { command: string; args?: Record<string, unknown> }) => invoke(command, args),
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: ["library"] });
      void client.invalidateQueries({ queryKey: ["home"] });
    },
  });
  const change = (command: string, args?: Record<string, unknown>) =>
    mutation.mutate(args ? { command, args } : { command });
  const data = snapshot.data;
  const cards = sample ?? data?.cards ?? [];
  const current = data?.collections.find((entry) => entry.id === collection);
  const visible = tab === "Collections" ? members.data ?? [] : cards.filter((card) =>
    (tab !== "Movies" || card.kind === "movie") &&
    (tab !== "Series" || card.kind === "series") &&
    (tab !== "My List" || card.saved) &&
    (tab !== "Watched" || data?.watched.includes(card.id)) &&
    (tab !== "Unfinished" || data?.unfinished.includes(card.id)));

  return <section className={styles.page}>
    <h1>Library</h1>
    <form className={styles.toolbar} onSubmit={(event) => { event.preventDefault(); play({ file: localPath.trim() }); }}>
      <label>Local video<input value={localPath} onChange={(event) => setLocalPath(event.target.value)} placeholder="Path to a video file" /></label>
      <button type="submit" className={styles.button} disabled={!localPath.trim()}>Play file</button>
    </form>
    <div className={styles.toolbar} role="tablist" aria-label="Library views">
      {tabs.map((item) => <button key={item} role="tab" aria-selected={tab === item} className={styles.button}
        onClick={() => setTab(item)}>{item}</button>)}
    </div>
    {snapshot.isPending && !sample && <p role="status" className={styles.status}>Loading your library…</p>}
    {(snapshot.isError || members.isError || mutation.isError) && <p role="alert" className={styles.error}>
      {String(mutation.error ?? members.error ?? snapshot.error)}{" "}
      {snapshot.isError && <button className={styles.button} onClick={() => void snapshot.refetch()}>Retry</button>}
    </p>}
    {notice && <p className={styles.status} role="status">{notice}</p>}
    {tab === "Statistics" && data && <div className={styles.panel}>
      <h2>Viewing statistics</h2>
      <dl className={styles.counts}>
        <div><dt>Estimated time watched</dt><dd>{Math.round(data.stats.minutes)} min</dd></div>
        <div><dt>Movies finished</dt><dd>{data.stats.movies}</dd></div>
        <div><dt>Episodes finished</dt><dd>{data.stats.episodes}</dd></div>
        <div><dt>Current streak</dt><dd>{data.stats.streak} days</dd></div>
        <div><dt>Completion rate</dt><dd>{data.stats.completionRate == null ? "—" : `${Math.round(data.stats.completionRate * 100)}%`}</dd></div>
      </dl>
      {!!data.stats.topGenres.length && <p>Top genres: {data.stats.topGenres.join(" · ")}</p>}
    </div>}
    {tab === "History" && data && <div className={styles.panel}>
      <h2>Recent activity</h2>
      {data.history.length ? <ul className={styles.history}>{data.history.map((entry, index) => <li key={index}>
        <span>{entry.title}{entry.episode != null && ` · S${entry.season} E${entry.episode}`}</span>
        <span>{entry.finished ? "Watched" : "In progress"}</span>
        <time dateTime={new Date(entry.updatedAt * 1_000).toISOString()}>
          {new Date(entry.updatedAt * 1_000).toLocaleDateString()}
        </time>
      </li>)}</ul> : <p>No viewing activity yet.</p>}
      <button className={styles.button} onClick={() => setConfirm("history")}>Clear viewing history</button>
    </div>}
    {tab === "Continue watching" && <div className={styles.cards}>
      {data?.continueWatching.map((entry) => <div className={styles.panel} key={`${entry.card.id}:${entry.episode}`}>
        <h2>{entry.card.title}</h2>
        <p>{entry.remainingMinutes == null ? "In progress" : `${entry.remainingMinutes} min left`}</p>
        <button className={styles.button} onClick={() => open(entry.card, entry)}>Resume</button>{" "}
        <button className={styles.button} onClick={() => {
          change("library_dismiss", { card: entry.card.id, season: entry.season, episode: entry.episode, undo: false });
          setDismissed(entry);
        }}>Dismiss</button>
      </div>)}
      {!data?.continueWatching.length && <p className={styles.status}>Nothing is in progress.</p>}
      {dismissed && <button className={styles.button} onClick={() => {
        change("library_dismiss", { card: dismissed.card.id, season: dismissed.season, episode: dismissed.episode, undo: true });
        setDismissed(undefined);
      }}>Undo dismissal</button>}
    </div>}
    {tab === "Collections" && <>
      <form className={styles.toolbar} onSubmit={(event) => {
        event.preventDefault();
        mutation.mutate({ command: "library_create_collection", args: { name, genre: smart ? genre : null } }, {
          onSuccess: (id) => { setCollection(String(id)); setName(""); setGenre(""); setNotice("Collection saved."); },
        });
      }}>
        <label>Name <input value={name} onChange={(event) => setName(event.target.value)} required maxLength={100} /></label>
        <label><input type="checkbox" checked={smart} onChange={(event) => setSmart(event.target.checked)} /> Smart collection</label>
        {smart && <label>Genre <input value={genre} onChange={(event) => setGenre(event.target.value)} required maxLength={60} /></label>}
        <button className={styles.button} disabled={mutation.isPending}>Create collection</button>
      </form>
      <div className={styles.toolbar}>
        <GlassSelect label="Collection" value={collection} placeholder="Choose a collection" onChange={(value) => { setCollection(value); setName(""); }}
          options={(data?.collections ?? []).map((item) => [item.id, item.name, `${item.size}${item.smart ? ", smart" : ""}`] as const)} />
        {current && <>
          <button className={styles.button} disabled={!name.trim() || mutation.isPending}
            onClick={() => change("library_edit_collection", { id: current.id, name })}>Rename using entered name</button>
          <button className={styles.button} onClick={() => setConfirm("collection")}>Delete collection</button>
        </>}
      </div>
    </>}
    {tab !== "Statistics" && tab !== "History" && tab !== "Continue watching" && (visible.length ?
      <CatalogGrid cards={visible} open={open} action={tab === "Collections" && current && !current.smart ? (card) =>
        <button className={styles.tileAction} disabled={mutation.isPending}
          onClick={() => change("library_collection_member", { collection: current.id, card: card.id, add: false })}>Remove from collection</button>
        : tab === "Watched" ? (card) => card.kind === "movie" && <button className={styles.tileAction} disabled={mutation.isPending}
          onClick={() => change("library_mark_watched", { card: card.id, watched: false })}>Mark unwatched</button>
        : undefined} /> : !snapshot.isPending && <p className={styles.status}>No titles in this view.</p>)}
    {confirm && <ConfirmDialog title={confirm === "history" ? "Clear viewing history?" : "Delete this collection?"}
      description={confirm === "history" ? "This clears viewing progress and statistics for this profile."
        : "This removes the collection and keeps its titles in your catalog."} confirmLabel={confirm === "history" ? "Clear history" : "Delete collection"}
      close={() => setConfirm(undefined)} confirm={() => {
        if (confirm === "history") change("library_clear_history");
        else { change("library_edit_collection", { id: collection, name: null }); setCollection(""); }
      }} />}
  </section>;
}
