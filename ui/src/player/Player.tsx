import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { CSSProperties, ReactNode, RefObject } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { listen } from "@tauri-apps/api/event";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import * as Slider from "@radix-ui/react-slider";
import {
  ArrowLeft, AudioLines, Captions, Check, ChevronLeft, ChevronRight, Gauge, ListVideo, LoaderCircle, Maximize, Minimize,
  MonitorPlay, Pause, Play, RotateCcw, RotateCw, SkipForward, Volume1, Volume2, VolumeX,
} from "lucide-react";

import { cinematic, DEFAULT_PARAMS, GLIDE, GlassStage, GlassSurface, useGlide } from "../glass";
import { artworkUrl } from "../homeArtwork";
import { EpisodeStill, useSpoilers } from "../EpisodeStill";
import { SUBTITLE_CHOICES } from "../subtitleLook";
import type { ExternalSubtitle } from "../types/generated/ExternalSubtitle";
import type { PlayerAppearance } from "../types/generated/PlayerAppearance";
import type { PlayerStatusSnapshot } from "../types/generated/PlayerStatusSnapshot";
import type { StreamFacts } from "../types/generated/StreamFacts";
import type { WatchDetails } from "../types/generated/WatchDetails";
import type { WatchSource } from "../types/generated/WatchSource";
import { WindowControls } from "../WindowControls";
import { languageName, trackNames } from "./language";
import { usePlayback, type PlayRequest } from "./playback";
import { useVideoPixels } from "./useVideoPixels";
import styles from "./Player.module.css";

type Menu = "audio" | "subtitles" | "quality" | "speed" | "episodes" | "volume";

const IDLE_MS = 2600;
/** These open from the controls on the left; the others open on the right. */
const LEFT: readonly (Menu | undefined)[] = ["audio", "subtitles"];

function clock(seconds: number) {
  const total = Math.max(0, Math.floor(Number.isFinite(seconds) ? seconds : 0));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor(total / 60) % 60;
  const rest = String(total % 60).padStart(2, "0");
  return hours ? `${hours}:${String(minutes).padStart(2, "0")}:${rest}` : `${minutes}:${rest}`;
}

/** Glass that glides in and out, and can turn round halfway. It fades with --glass-opacity, so the picture stays visible through it. */
function Pane({ shown, reduced, rise = 14, origin = "50% 100%", className, children, round, calm, label, surface }: {
  shown: boolean; reduced: boolean; rise?: number; origin?: string; className?: string | undefined; children: ReactNode;
  round?: boolean; calm?: boolean; label?: string; surface?: RefObject<HTMLDivElement | null>;
}) {
  const own = useRef<HTMLDivElement>(null);
  const box = surface ?? own;
  useGlide(shown ? 1 : 0, reduced ? 1 : GLIDE, (value) => {
    const style = box.current?.style;
    if (!style) return;
    style.setProperty("--glass-opacity", value.toFixed(4));
    style.transform = value === 1 || reduced ? "" : `translateY(${(1 - value) * rise}px) scale(${0.96 + 0.04 * value})`;
    style.visibility = value < 0.01 && !shown ? "hidden" : "visible";
  });
  return <GlassSurface ref={box} className={`${styles.pane} ${className ?? ""}`} style={{ transformOrigin: origin }}
    {...(round ? { round } : {})} {...(calm ? { calm } : {})}>
    <div className={styles.paneBody} inert={!shown} {...(label ? { role: "group", "aria-label": label } : {})}>{children}</div>
  </GlassSurface>;
}

function Tool({ label, onClick, disabled, active, main, children, expanded }: {
  label: string; onClick: () => void; disabled?: boolean; active?: boolean; main?: boolean; expanded?: boolean; children: ReactNode;
}) {
  return <button type="button" className={styles.tool} title={label} aria-label={label} disabled={disabled}
    data-main={main} aria-expanded={expanded} data-active={active || expanded || undefined} onClick={onClick}><span>{children}</span></button>;
}

function Choice({ selected, name, note, onClick, disabled }: {
  selected: boolean; name: string; note?: string | undefined; onClick: () => void; disabled?: boolean;
}) {
  return <button type="button" role="menuitemradio" aria-checked={selected} className={styles.choice} disabled={disabled} onClick={onClick}>
    <Check size={16} aria-hidden="true" /><span>{name}</span>{note && <small>{note}</small>}
  </button>;
}

function Segments<T extends string>({ label, value, options, onChange }: {
  label: string; value: T; options: readonly (readonly [T, string])[]; onChange: (value: T) => void;
}) {
  return <div className={styles.field} role="radiogroup" aria-label={label}><span>{label}</span>
    <div className={styles.segments}>{options.map(([id, text]) =>
      <button key={id} type="button" role="radio" aria-checked={value === id} onClick={() => onChange(id)}>{text}</button>)}</div>
  </div>;
}

function Track({ value, max, step, label, vertical = false, buffered, disabled, onChange, onCommit, valueText }: {
  value: number; max: number; step: number; label: string; vertical?: boolean; buffered?: number | undefined; disabled?: boolean;
  onChange: (value: number) => void; onCommit?: (value: number) => void; valueText?: string;
}) {
  return <Slider.Root className={styles.slider} orientation={vertical ? "vertical" : "horizontal"} value={[Math.min(value, max)]}
    max={max} step={step} disabled={!!disabled}
    onValueChange={([next]) => { if (next !== undefined) onChange(next); }}
    onValueCommit={([next]) => { if (next !== undefined) onCommit?.(next); }}>
    <Slider.Track className={styles.sliderTrack}>
      {buffered !== undefined && <i className={styles.buffered} style={{ width: `${Math.min(100, buffered / max * 100)}%` }} />}
      <Slider.Range className={styles.sliderRange} />
    </Slider.Track>
    <Slider.Thumb className={styles.sliderThumb} aria-label={label} aria-valuetext={valueText} />
  </Slider.Root>;
}

/** Find sources, then start the first that opens. */
async function open(request: PlayRequest, client: ReturnType<typeof useQueryClient>, cancelled: () => boolean) {
  if (request.file) return invoke("player_play_local", { path: request.file });
  const card = request.card;
  if (!card) throw new Error("Choose a title to play");
  let episode = request.episode;
  if (card.kind === "series" && !episode) {
    const details = await client.fetchQuery({
      queryKey: ["watch-details", card.id],
      queryFn: () => invoke<WatchDetails>("watch_details", { id: card.id }),
      staleTime: 60_000,
    });
    if (details.next?.season == null || details.next.episode == null) {
      throw new Error(details.episodesError ?? "No episode of this show is available yet.");
    }
    episode = { season: details.next.season, episode: details.next.episode };
  }
  if (cancelled()) return;
  const sources = await invoke<WatchSource[]>("watch_sources", {
    id: card.id, season: episode?.season ?? null, episode: episode?.episode ?? null,
  });
  if (cancelled()) return;
  await invoke("watch_play", { ids: sources.map((source) => source.id) });
}

export function Player({ request, reduced }: { request: PlayRequest; reduced: boolean }) {
  const client = useQueryClient();
  const { start, finish, uncovered, setUncovered } = usePlayback();
  const [failure, setFailure] = useState<string>();
  const [opening, setOpening] = useState(true);
  const [notice, setNotice] = useState<string>();
  const [menu, setMenu] = useState<Menu>();
  // Each side keeps its content while it glides away.
  const last = useRef<{ left?: Menu; right?: Menu }>({});
  if (menu && menu !== "volume") last.current[LEFT.includes(menu) ? "left" : "right"] = menu;
  const [pinned, setPinned] = useState(false);
  const [awake, setAwake] = useState(true);
  const [focus, setFocus] = useState(false);
  const [scrub, setScrub] = useState<number>();
  const [level, setLevel] = useState<number>();
  const [fullscreen, setFullscreen] = useState(false);
  const [glassFailed, setGlassFailed] = useState(false);
  const [logoFailed, setLogoFailed] = useState(false);
  const attempt = useRef(0);
  const idle = useRef(0);
  const leaveVolume = useRef(0);
  const surface = useRef<HTMLDivElement>(null);
  const card = request.card;

  const begin = useCallback(() => {
    const mine = ++attempt.current;
    const cancelled = () => attempt.current !== mine;
    setFailure(undefined);
    setOpening(true);
    setMenu(undefined);
    setNotice(undefined);
    open(request, client, cancelled).then(
      () => { if (!cancelled()) { setOpening(false); void client.invalidateQueries({ queryKey: ["playerSnapshot"] }); } },
      (error) => { if (!cancelled()) { setOpening(false); setFailure(error instanceof Error ? error.message : String(error)); } },
    );
  }, [request, client]);
  useEffect(() => {
    // Deferred so that a remount in development does not search twice.
    const timer = window.setTimeout(begin);
    return () => { window.clearTimeout(timer); attempt.current++; };
  }, [begin]);

  const { data: snapshot } = useQuery({
    queryKey: ["playerSnapshot"],
    queryFn: () => invoke<PlayerStatusSnapshot>("player_get_snapshot"),
    // The picture is shown at the first report that it plays, so ask often until then.
    refetchInterval: (query) => query.state.data?.phase === "loading" ? 50 : 200,
    refetchIntervalInBackground: true,
    gcTime: 0,
  });
  const phase = opening ? "loading" : snapshot?.phase ?? "loading";
  const ready = phase === "playing" || phase === "paused";
  const waiting = opening || phase === "loading" || phase === "idle" || !!snapshot?.startingNext;
  const problem = failure ?? (!opening && phase === "error" ? snapshot?.errorMessage ?? "This video could not be played." : undefined);

  const close = useCallback(async () => {
    attempt.current++;
    // The page must be opaque again before the video goes away behind it.
    finish();
    await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    await invoke("player_stop").catch(() => {});
  }, [finish]);

  useEffect(() => { setUncovered(ready); }, [ready, setUncovered]);
  // Finished with nothing to follow: go back to where the viewer came from. A
  // player that never showed a picture has not finished; its state is an old one.
  const played = useRef(false);
  if (opening) played.current = false;
  else if (ready) played.current = true;
  const ended = !opening && played.current && (phase === "ended" || phase === "idle") && !snapshot?.startingNext;
  useEffect(() => {
    if (!ended) return;
    const timer = window.setTimeout(() => void close(), 500);
    return () => window.clearTimeout(timer);
  }, [ended, close]);
  useEffect(() => {
    const failed = listen<string>("watch-autoplay-error", ({ payload }) => setFailure(payload));
    return () => { void failed.then((remove) => remove()); };
  }, []);
  useEffect(() => {
    const app = getCurrentWindow();
    const read = () => void app.isFullscreen().then(setFullscreen);
    read();
    const resized = app.onResized(read);
    return () => { void resized.then((remove) => remove()); };
  }, []);

  const wake = useCallback(() => {
    setAwake(true);
    window.clearTimeout(idle.current);
    idle.current = window.setTimeout(() => setAwake(false), IDLE_MS);
  }, []);
  useEffect(() => { wake(); return () => window.clearTimeout(idle.current); }, [wake, phase]);

  const controls = ready && !problem && (awake || focus || !!menu || phase === "paused" || scrub !== undefined);
  useEffect(() => {
    if (!ready) return;
    void invoke("player_controls_visible", { visible: controls });
  }, [controls, ready]);
  const pixels = useVideoPixels(controls, phase === "paused");
  const facts = useQuery({
    queryKey: ["streamFacts"],
    enabled: controls,
    queryFn: () => invoke<StreamFacts>("player_stream_facts"),
    refetchInterval: 1000,
    gcTime: 0,
  }).data;
  const appearance = useQuery({
    queryKey: ["playerAppearance"],
    queryFn: () => invoke<PlayerAppearance>("player_appearance", { change: null }),
  }).data;
  const series = card?.kind === "series";
  const details = useQuery({
    queryKey: ["watch-details", card?.id],
    enabled: !!card,
    staleTime: 60_000,
    queryFn: () => invoke<WatchDetails>("watch_details", { id: card?.id }),
  }).data;
  const session = snapshot?.subtitleSession ?? undefined;
  const online = useQuery({
    queryKey: ["externalSubtitles", session],
    enabled: !!session,
    staleTime: Infinity,
    queryFn: () => invoke<ExternalSubtitle[]>("player_find_subtitles"),
  });

  function run(operation: Promise<unknown>) {
    setNotice(undefined);
    void operation.then(() => client.invalidateQueries({ queryKey: ["playerSnapshot"] }),
      (error) => setNotice(String(error)));
  }
  const position = scrub ?? snapshot?.positionSecs ?? 0;
  const duration = snapshot?.durationSecs ?? 0;
  const seek = (target: number) => {
    const next = Math.max(0, duration ? Math.min(duration, target) : target);
    run(invoke("player_seek", { positionSecs: next }));
  };
  const togglePause = () => run(invoke("player_toggle_pause"));
  const toggleMute = () => run(invoke("player_toggle_mute"));
  const setVolume = (volume: number) => run(invoke("player_set_volume", { volume: Math.max(0, Math.min(100, volume)) }));
  const setSpeed = (speed: number) => run(invoke("player_speed", { speed: Math.max(.25, Math.min(4, speed)) }));
  const toggleFullscreen = () => run(invoke<boolean>("player_toggle_fullscreen").then(setFullscreen));
  const selectTrack = (kind: string, id: number | null) => run(invoke("player_select_track", { kind, id }));
  const restyle = (change: Partial<PlayerAppearance>) => {
    if (!appearance) return;
    const next = { ...appearance, ...change };
    client.setQueryData(["playerAppearance"], next);
    run(invoke("player_appearance", { change: next }));
  };
  const next = snapshot?.nextSeason != null && snapshot.nextEpisode != null
    ? { season: snapshot.nextSeason, episode: snapshot.nextEpisode } : undefined;
  const playEpisode = (episode: { season: number; episode: number }) => {
    if (card) start({ card, episode });
  };
  const show = (name: Menu) => { setPinned(name === "volume"); setMenu((current) => current === name && (name !== "volume" || pinned) ? undefined : name); };

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      wake();
      if (event.key === "Escape") {
        event.preventDefault();
        if (menu) setMenu(undefined);
        else if (fullscreen) toggleFullscreen();
        else void close();
        return;
      }
      if (!ready || !snapshot || event.ctrlKey || event.altKey || event.metaKey) return;
      const target = event.target instanceof HTMLElement ? event.target : undefined;
      if (target?.closest("input, [role=slider]")) return;
      const key = event.key.toLowerCase();
      const jump = event.shiftKey ? 60 : 10;
      const actions: Record<string, () => void> = {
        k: togglePause, j: () => seek(snapshot.positionSecs - jump), l: () => seek(snapshot.positionSecs + jump),
        arrowleft: () => seek(snapshot.positionSecs - jump), arrowright: () => seek(snapshot.positionSecs + jump),
        m: toggleMute, f: toggleFullscreen, "[": () => setSpeed(snapshot.speed - .25), "]": () => setSpeed(snapshot.speed + .25),
        ...(target?.closest("[data-list]") ? {} : {
          arrowup: () => setVolume(snapshot.volume + 5), arrowdown: () => setVolume(snapshot.volume - 5),
        }),
        ...(target instanceof HTMLButtonElement ? {} : { " ": togglePause }),
        ...(next ? { n: () => playEpisode(next) } : {}),
      };
      const action = actions[key];
      if (!action) return;
      event.preventDefault();
      action();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  const audio = useMemo(() => trackNames(snapshot?.tracks.filter((track) => track.kind === "audio") ?? []), [snapshot?.tracks]);
  const subtitles = useMemo(() => trackNames(snapshot?.tracks.filter((track) => track.kind === "subtitle") ?? []), [snapshot?.tracks]);
  const volume = level ?? snapshot?.volume ?? 100;
  const silent = !!snapshot?.muted || volume === 0;
  const VolumeIcon = silent ? VolumeX : volume < 50 ? Volume1 : Volume2;
  const at = snapshot?.season != null && snapshot.episode != null
    ? { season: snapshot.season, episode: snapshot.episode } : request.episode;
  const episode = details?.episodes.find((item) => item.season === at?.season && item.episode === at?.episode);
  const heading = card?.title ?? snapshot?.activeTitle ?? "Video";
  const subheading = at ? `Season ${at.season}, Episode ${at.episode}${episode ? ` · ${episode.title}` : ""}` : undefined;
  const endingSoon = ready && !!next && duration > 120 && duration - position < 40;
  const hoverVolume = {
    onPointerEnter: () => { window.clearTimeout(leaveVolume.current); if (!menu) { setPinned(false); setMenu("volume"); } },
    onPointerLeave: () => {
      window.clearTimeout(leaveVolume.current);
      if (!pinned) leaveVolume.current = window.setTimeout(() => setMenu((current) => current === "volume" ? undefined : current), 260);
    },
  };

  const menuContent = (panel: Menu | undefined) => <>
    {panel === "audio" && <><h2>Audio</h2><div role="menu">{audio.map(({ track, name, note }) =>
      <Choice key={track.id} name={name} note={note} selected={track.selected} onClick={() => selectTrack("audio", track.id)} />)}</div></>}
    {panel === "subtitles" && <SubtitleMenu tracks={subtitles} online={online} snapshot={snapshot} appearance={appearance} restyle={restyle}
      select={(id) => selectTrack("subtitle", id)} load={(id) => run(invoke("player_load_subtitle", { id }))}
      shift={(seconds) => run(invoke("player_delay", { kind: "subtitle", seconds }))} />}
    {panel === "quality" && <>
      <h2>Quality</h2>
      <div role="menu">{snapshot?.qualities.length ? snapshot.qualities.map((quality) =>
        <Choice key={quality} name={quality >= 2160 ? "4K" : `${quality}p`} selected={quality === snapshot.quality}
          onClick={() => run(invoke("player_switch_quality", { quality }))} />)
        : <Choice name={facts?.height ? `${facts.height}p` : "Original"} selected onClick={() => {}} />}</div>
      {appearance && <Segments label="Picture" value={appearance.fill ? "fill" : "fit"} options={[["fit", "Fit"], ["fill", "Fill"]]}
        onChange={(value) => restyle({ fill: value === "fill" })} />}
      <details className={styles.technical}><summary>Technical details</summary><dl>
        {([["Picture", facts?.width && facts.height ? `${facts.width} × ${facts.height}` : undefined], ["Video", facts?.videoCodec?.toUpperCase()],
          ["Audio", snapshot?.tracks.find((track) => track.kind === "audio" && track.selected)?.detail || facts?.audioCodec?.toUpperCase()],
          ["Decoder", facts?.decoder ? facts.decoder === "no" ? "Software" : `Hardware (${facts.decoder})` : undefined],
          ["Dropped frames", facts?.droppedFrames ?? undefined]] as const).map(([name, value]) =>
          value !== undefined && value !== "" && <div key={name}><dt>{name}</dt><dd>{value}</dd></div>)}
      </dl></details>
    </>}
    {panel === "speed" && <><h2>Speed</h2><div role="menu">{[.5, .75, 1, 1.25, 1.5, 1.75, 2].map((speed) =>
      <Choice key={speed} name={speed === 1 ? "Normal" : `${speed}×`} selected={snapshot?.speed === speed} onClick={() => setSpeed(speed)} />)}</div></>}
    {panel === "episodes" && card && details && <EpisodeMenu card={card} details={details} current={at} play={playEpisode} />}
  </>;

  return <div ref={surface} className={styles.player} data-video={uncovered && !problem} data-idle={ready && !controls}
    data-glass={pixels && !glassFailed ? "live" : "plain"} role="dialog" aria-label={`Playing ${heading}`}
    onPointerMove={wake} onPointerDown={wake}
    onFocus={(event) => setFocus(event.target.matches(":focus-visible"))}
    onBlur={(event) => { if (!event.currentTarget.contains(event.relatedTarget)) setFocus(false); }}>
    <div className={styles.cover} aria-hidden={uncovered && !problem}>
      {card?.hasBackdrop && <img src={artworkUrl(card, "stage")} alt="" onError={(event) => { event.currentTarget.hidden = true; }} />}
      <div className={styles.waiting}>
        {details?.hasLogo && card && !logoFailed
          ? <img className={styles.logo} src={artworkUrl(card, "logo")} alt={heading} onError={() => setLogoFailed(true)} />
          : <h1 dir="auto">{heading}</h1>}
        {subheading && <p>{subheading}</p>}
        {problem ? <div role="alert" className={styles.problem}>
          <p>{problem}</p>
          <div><button type="button" className={styles.solid} onClick={begin}>Try again</button>
            <button type="button" className={styles.quiet} onClick={() => void close()}>Go back</button></div>
        </div> : waiting && <p role="status" className={styles.status}><LoaderCircle size={17} />
          {snapshot?.startingNext ? "Starting the next episode" : opening ? "Finding the best video" : "Opening the video"}</p>}
      </div>
    </div>
    <div className={styles.click} onClick={() => { if (menu) setMenu(undefined); else if (ready) togglePause(); }}
      onDoubleClick={toggleFullscreen} />
    {ready && snapshot?.buffering && <div className={styles.buffering} role="status" aria-label="Buffering"><LoaderCircle size={44} /></div>}
    <GlassStage technique={cinematic} params={DEFAULT_PARAMS} source={pixels} backdrop="none" className={styles.stage ?? ""}
      onStatus={(message) => setGlassFailed(message !== null)}>
      <Pane shown={controls || (!uncovered && !ended) || !!problem} reduced={reduced} rise={-10} round className={styles.back}>
        <button type="button" aria-label="Back" title="Back" onClick={() => void close()}><ArrowLeft size={20} /></button>
      </Pane>
      <Pane shown={controls} reduced={reduced} rise={26} className={styles.bar} label="Playback controls">
        <div className={styles.timeline}>
          <time>{clock(position)}</time>
          <Track value={position} max={Math.max(duration, 1)} step={1} label="Seek" valueText={`${clock(position)} of ${clock(duration)}`}
            disabled={!ready || duration <= 0} buffered={facts?.bufferedUntil ?? undefined} onChange={setScrub}
            onCommit={(value) => run(invoke("player_seek", { positionSecs: value }).finally(() => window.setTimeout(() => setScrub(undefined), 250)))} />
          <time>{clock(duration)}</time>
        </div>
        <div className={styles.tools}>
          <div className={styles.cluster}>
            <div {...hoverVolume}><Tool label="Volume" expanded={menu === "volume"} onClick={() => show("volume")}><VolumeIcon size={20} /></Tool></div>
            <Tool label="Subtitles" expanded={menu === "subtitles"} onClick={() => show("subtitles")}><Captions size={20} /></Tool>
            {audio.length > 0 && <Tool label="Audio" expanded={menu === "audio"} onClick={() => show("audio")}><AudioLines size={19} /></Tool>}
          </div>
          <div className={styles.cluster}>
            <Tool label="Back 10 seconds" onClick={() => seek(position - 10)}><RotateCcw size={20} /><em>10</em></Tool>
            <Tool main label={phase === "paused" ? "Play" : "Pause"} onClick={togglePause}>
              {phase === "paused" ? <Play size={20} fill="currentColor" /> : <Pause size={20} fill="currentColor" strokeWidth={.5} />}</Tool>
            <Tool label="Forward 10 seconds" onClick={() => seek(position + 10)}><RotateCw size={20} /><em>10</em></Tool>
          </div>
          <div className={styles.cluster}>
            {next && <Tool label="Next episode" onClick={() => playEpisode(next)}><SkipForward size={19} /></Tool>}
            {series && !!details?.episodes.length && <Tool label="Episodes" expanded={menu === "episodes"} onClick={() => show("episodes")}><ListVideo size={20} /></Tool>}
            <Tool label="Quality" expanded={menu === "quality"} onClick={() => show("quality")}><MonitorPlay size={19} /></Tool>
            <Tool label="Speed" expanded={menu === "speed"} onClick={() => show("speed")}>
              {snapshot && snapshot.speed !== 1 ? <b>{snapshot.speed}×</b> : <Gauge size={19} />}</Tool>
            <Tool label={fullscreen ? "Exit fullscreen" : "Fullscreen"} onClick={toggleFullscreen}>
              {fullscreen ? <Minimize size={19} /> : <Maximize size={19} />}</Tool>
          </div>
        </div>
      </Pane>
      <Pane shown={controls && menu === "volume"} reduced={reduced} calm rise={10} className={styles.volume} label="Volume">
        <div className={styles.volumeBody} {...hoverVolume}>
          <output>{Math.round(volume)}</output>
          <Track vertical value={silent && !level ? 0 : volume} max={100} step={1} label="Volume" valueText={`${Math.round(volume)}%`}
            onChange={(value) => { setLevel(value); void invoke("player_set_volume", { volume: value }).catch(() => {}); }}
            onCommit={(value) => { setVolume(value); window.setTimeout(() => setLevel(undefined), 300); }} />
          <Tool label={snapshot?.muted ? "Unmute" : "Mute"} active={!!snapshot?.muted} onClick={toggleMute}><VolumeX size={18} /></Tool>
        </div>
      </Pane>
      {(["left", "right"] as const).map((side) => <Pane key={side} calm reduced={reduced} origin={side === "left" ? "15% 100%" : "85% 100%"}
        shown={controls && !!menu && menu !== "volume" && LEFT.includes(menu) === (side === "left")} rise={10}
        className={`${styles.menu} ${side === "left" ? styles.left : ""} ${last.current[side] === "episodes" ? styles.wide : ""}`}>
        <div className={styles.menuBody} data-list>{menuContent(last.current[side])}</div>
      </Pane>)}
      <Pane shown={endingSoon && !menu} reduced={reduced} round className={styles.next}>
        <button type="button" onClick={() => { if (next) playEpisode(next); }}><SkipForward size={17} /> Next episode</button>
      </Pane>
    </GlassStage>
    <div className={styles.titles} data-visible={controls}>
      <strong dir="auto">{heading}</strong>{subheading && <span dir="auto">{subheading}</span>}
    </div>
    {notice && <p className={styles.notice} role="alert">{notice}<button type="button" onClick={() => setNotice(undefined)}>Dismiss</button></p>}
    {!fullscreen && <div className={styles.windowBar} data-visible={!ready || controls || !!problem}><WindowControls /></div>}
  </div>;
}

function SubtitleMenu({ tracks, online, snapshot, appearance, restyle, select, load, shift }: {
  tracks: ReturnType<typeof trackNames>;
  online: { data: ExternalSubtitle[] | undefined; isFetching: boolean; isError: boolean; refetch: () => unknown };
  snapshot: PlayerStatusSnapshot | undefined; appearance: PlayerAppearance | undefined;
  restyle: (change: Partial<PlayerAppearance>) => void;
  select: (id: number | null) => void; load: (id: string) => void; shift: (seconds: number) => void;
}) {
  const [page, setPage] = useState<"tracks" | "online" | "style">("tracks");
  const delay = snapshot?.subtitleDelay ?? 0;
  const languages = useMemo(() => {
    const groups = new Map<string, ExternalSubtitle[]>();
    for (const item of online.data ?? []) {
      const name = languageName(item.language);
      groups.set(name, [...groups.get(name) ?? [], item]);
    }
    return [...groups];
  }, [online.data]);
  // The best match in the viewer's language, Arabic and English, unless the
  // video already has it. The list arrives with the preferred language first.
  const direct = languages.filter(([name], index) => (index === 0 || name === "Arabic" || name === "English")
    && !tracks.some((track) => track.track.language && languageName(track.track.language) === name));
  if (page !== "tracks") return <>
    <h2><button type="button" className={styles.turn} onClick={() => setPage("tracks")}><ChevronLeft size={18} />
      {page === "online" ? "More subtitles" : "Appearance and timing"}</button></h2>
    {page === "online" && <>
      {online.isFetching && <p role="status">Searching online</p>}
      {online.isError && <p role="alert">Subtitles could not be loaded. <button type="button" className={styles.link} onClick={() => online.refetch()}>Retry</button></p>}
      {online.data?.length === 0 && <p>No other subtitles were found for this video.</p>}
      {languages.map(([name, items]) => <section key={name}><h3>{name}</h3>{items.slice(0, 6).map((item) =>
        <Choice key={item.id} name={item.title} note={item.title === item.provider ? undefined : item.provider} selected={false} onClick={() => load(item.id)} />)}</section>)}
    </>}
    {page === "style" && appearance && <>
      <div className={styles.field}><span>Timing</span><div className={styles.stepper}>
        <button type="button" aria-label="Show subtitles 0.1 seconds earlier" onClick={() => shift(Math.round(delay * 10 - 1) / 10)}>−</button>
        <button type="button" aria-label="Reset subtitle timing" onClick={() => shift(0)}>{delay > 0 ? "+" : ""}{delay.toFixed(1)} s</button>
        <button type="button" aria-label="Show subtitles 0.1 seconds later" onClick={() => shift(Math.round(delay * 10 + 1) / 10)}>+</button></div></div>
      {SUBTITLE_CHOICES.map(({ key, label, options }) => <Segments key={key} label={label} value={String(appearance[key])}
        options={options.map(([id, name]) => [id, name] as const)}
        onChange={(value) => restyle({ [key]: typeof appearance[key] === "number" ? Number(value) : value })} />)}
      <Segments label="Styled subtitles" value={appearance.subtitleStyles ? "own" : "mine"} options={[["own", "As designed"], ["mine", "My style"]]}
        onChange={(value) => restyle({ subtitleStyles: value === "own" })} />
    </>}
  </>;
  return <>
    <h2>Subtitles</h2>
    <div role="menu">
      <Choice name="Off" selected={!tracks.some(({ track }) => track.selected)} onClick={() => select(null)} />
      {tracks.map(({ track, name, note }) => <Choice key={track.id} name={name} note={note} selected={track.selected} onClick={() => select(track.id)} />)}
      {direct.map(([name, [best]]) => best && <Choice key={best.id} name={name} note="Online" selected={false} onClick={() => load(best.id)} />)}
    </div>
    {online.isFetching && !direct.length && <p role="status">Searching for more languages</p>}
    <hr />
    {snapshot?.subtitleSession && <button type="button" className={styles.link} onClick={() => setPage("online")}>More subtitles
      <small>{online.isFetching ? "Searching" : online.data ? online.data.length || "None" : ""}</small><ChevronRight size={16} /></button>}
    <button type="button" className={styles.link} onClick={() => setPage("style")}>Appearance and timing<ChevronRight size={16} /></button>
  </>;
}

function GuardedStill({ card, item }: { card: NonNullable<PlayRequest["card"]>; item: WatchDetails["episodes"][number] }) {
  return <EpisodeStill card={card} item={item} hidden={useSpoilers(card, item).hidden} />;
}

function EpisodeMenu({ card, details, current, play }: {
  card: NonNullable<PlayRequest["card"]>; details: WatchDetails; current: { season: number; episode: number } | undefined;
  play: (episode: { season: number; episode: number }) => void;
}) {
  const seasons = [...new Set(details.episodes.map((item) => item.season))].sort((a, b) => (a || 999) - (b || 999));
  const [season, setSeason] = useState(current?.season ?? seasons[0]);
  const list = useRef<HTMLDivElement>(null);
  useEffect(() => { list.current?.querySelector("[aria-current]")?.scrollIntoView({ block: "center" }); }, [season]);
  return <>
    <div className={styles.seasons} role="tablist" aria-label="Seasons">{seasons.map((number) =>
      <button key={number} type="button" role="tab" aria-selected={number === season} onClick={() => setSeason(number)}>
        {number === 0 ? "Specials" : `Season ${number}`}</button>)}</div>
    <div ref={list} className={styles.episodes}>{details.episodes.filter((item) => item.season === season).map((item) => {
      const playing = item.season === current?.season && item.episode === current?.episode;
      return <button key={item.episode} type="button" disabled={!!item.unavailable || playing} aria-current={playing || undefined}
        onClick={() => play({ season: item.season, episode: item.episode })}>
        <span className={styles.thumb}><GuardedStill card={card} item={item} />
          {item.fraction > 0 && <i style={{ "--done": `${item.fraction * 100}%` } as CSSProperties} />}</span>
        <span><strong>{item.episode}. {item.title}</strong>
          <small>{playing ? "Playing now" : item.unavailable ?? [item.watched ? "Watched" : "", item.runtimeMinutes ? `${item.runtimeMinutes} min` : ""].filter(Boolean).join(" · ")}</small></span>
      </button>;
    })}</div>
  </>;
}
