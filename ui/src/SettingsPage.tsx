import { useEffect, useState } from "react";
import type { ReactNode } from "react";
import * as Slider from "@radix-ui/react-slider";
import { Blocks, Captions, CircleArrowDown, Info, Library, Palette, Play, Sparkles } from "lucide-react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Brand } from "./Brand";
import { ConfirmDialog } from "./ConfirmDialog";
import { ExtensionsPage } from "./ExtensionsPage";
import { GlassSelect, type Option } from "./GlassSelect";
import { languageName } from "./player/language";
import { SUBTITLE_CHOICES, subtitleStyle } from "./subtitleLook";
import type { PlayerAppearance } from "./types/generated/PlayerAppearance";
import type { ServiceState } from "./types/generated/ServiceState";
import type { SettingsView } from "./types/generated/SettingsView";
import type { UpdateState } from "./types/generated/UpdateState";
import styles from "./Settings.module.css";

const sections = [
  ["Appearance", Palette], ["Personalization", Sparkles], ["Playback", Play], ["Audio & Subtitles", Captions],
  ["Library", Library], ["Extensions", Blocks], ["Updates", CircleArrowDown], ["About", Info],
] as const;
type SectionName = (typeof sections)[number][0];

const languages: readonly Option[] = [
  ["en", "English"], ["ar", "Arabic"], ["fr", "French"],
  ["es", "Spanish"], ["de", "German"], ["it", "Italian"], ["pt", "Portuguese"],
  ["ja", "Japanese"], ["ko", "Korean"], ["zh", "Chinese"], ["tr", "Turkish"], ["ru", "Russian"],
];

function useSettingsChange() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (change: { name: string; value: boolean | number | string }) =>
      invoke<SettingsView>("settings_change", { change }),
    onSuccess: async (settings, change) => {
      client.setQueryData(["settings"], settings);
      const stale = { personalize: ["home-personal", "browse"], sampleArtwork: ["home"],
        originalTitles: ["home", "home-personal", "home-shelf", "browse", "search", "library", "watch-details", "related"] }[change.name] ?? [];
      for (const key of stale) void client.invalidateQueries({ queryKey: [key] });
    },
  });
}

function Group({ title, children }: { title?: string; children: ReactNode }) {
  return <section className={styles.group}>{title && <h2>{title}</h2>}<div className={styles.card}>{children}</div></section>;
}

function Row({ name, note, children }: { name: string; note?: string | undefined; children?: ReactNode }) {
  return <div className={styles.row}><div className={styles.text}>{name}{note && <small>{note}</small>}</div>{children}</div>;
}

export type { SectionName };

export function SettingsPage({ settings, error, startOver, first = "Appearance" }: {
  first?: SectionName | undefined;
  startOver: () => void; settings: SettingsView | undefined; error: unknown;
}) {
  const client = useQueryClient();
  const change = useSettingsChange();
  const [section, setSection] = useState<SectionName>(first);
  const [asking, setAsking] = useState<"taste" | "history">();
  const reset = useMutation({ mutationFn: () => invoke("taste_reset"), onSuccess: startOver });
  const forget = useMutation({ mutationFn: () => invoke("library_clear_history"), onSuccess: () => {
    for (const key of ["home", "home-personal", "library", "watch-details"]) void client.invalidateQueries({ queryKey: [key] });
  } });
  const updates = useUpdates();
  const save = (name: string, value: boolean | number | string) => change.mutate({ name, value });
  const toggle = (name: keyof SettingsView & string, label: string, note?: string) => settings && <Row name={label} note={note}>
    <input type="checkbox" role="switch" className={styles.switch} aria-label={label} checked={settings[name] === true} disabled={change.isPending}
      onChange={(event) => save(name, event.target.checked)} /></Row>;
  const select = (label: string, value: string, options: readonly Option[], onChange: (value: string) => void, note?: string) =>
    <Row name={label} note={note}><GlassSelect quiet label={label} value={value} options={options} disabled={change.isPending} onChange={onChange} /></Row>;
  function language(name: "audio" | "subtitle", label: string, current: string, note: string) {
    const options: Option[] = [...(name === "subtitle" ? [["automatic", "Automatic"], ["off", "Off"]] as const
      : [["", "Original language"]] as const), ...languages];
    if (!options.some(([id]) => id === current)) options.push([current, languageName(current)]);
    return select(label, current, options, (value) => save(name, value), note);
  }

  return <main className={styles.settings}>
    <h1>Settings</h1>
    <nav className={styles.sections} aria-label="Settings">{sections.map(([name, Icon]) =>
      <button key={name} type="button" aria-current={name === section ? "page" : undefined} onClick={() => setSection(name)}>
        <Icon size={18} strokeWidth={1.8} />{name}{name === "Updates" && updates.state?.available && <i className={styles.dot} aria-label="Update available" />}
      </button>)}</nav>
    <div className={styles.panel} key={section}>
      {error != null && <p className={styles.error} role="alert">{String(error)}</p>}
      {change.isError && <p className={styles.error} role="alert">{String(change.error)}</p>}
      {settings && section === "Appearance" && <>
        <Group>
          {select("Motion", settings.reduceMotion ? "reduced" : settings.fullMotion ? "full" : "system",
            [["system", "Use system setting"], ["full", "Full motion"], ["reduced", "Reduced motion"]],
            (mode) => mode === "full" ? save("fullMotion", true) : save("reduceMotion", mode === "reduced"))}
          {toggle("compactSidebar", "Compact navigation")}
          {settings.sampleAvailable && toggle("sampleArtwork", "Show sample artwork")}
        </Group>
        <Group title="Titles">
          {select("Title language", settings.originalTitles ? "original" : "english", [["english", "English"], ["original", "Original"]],
            (value) => save("originalTitles", value === "original"), "Search finds a title by any of its names.")}
        </Group>
      </>}
      {settings && section === "Personalization" && <>
        <Group>
          {toggle("personalize", "Personalize Home", "Rows and featured titles follow what you watch and save.")}
          <Row name="Choose new favorites" note="Lighthouse forgets your current favorites and starts over.">
            <button type="button" className={styles.button} disabled={reset.isPending} onClick={() => setAsking("taste")}>Start over</button></Row>
        </Group>
        {reset.isError && <p className={styles.error} role="alert">{String(reset.error)}</p>}
        <p className={styles.note}>Your taste stays on this computer.</p>
      </>}
      {settings && section === "Playback" && <Group>
        {toggle("resume", "Resume where you stopped")}
        {toggle("autoplay", "Play the next episode automatically")}
        <Volume value={settings.volume} save={(value) => save("volume", value)} />
        {select("Speed", String(settings.speed), [...new Set([.5, .75, 1, 1.25, 1.5, 1.75, 2, settings.speed])].sort((a, b) => a - b)
          .map((speed) => [String(speed), speed === 1 ? "Normal" : `${speed}×`] as const), (value) => save("speed", Number(value)))}
      </Group>}
      {settings && section === "Audio & Subtitles" && <>
        <Group>
          {language("audio", "Audio", settings.audio, "If a video does not have this language, its own first choice plays.")}
          {language("subtitle", "Subtitles", settings.subtitle, "Automatic means English. Other sources are searched when a video has none.")}
        </Group>
        <SubtitleLook />
      </>}
      {settings && section === "Library" && <>
        <Group title="Episodes">
          {toggle("hideSpoilers", "Hide spoilers in episode pictures", "Pictures of episodes you have not watched are blurred. You can still show them one by one.")}
        </Group>
        <Group title="History">
          <Row name="Clear viewing history" note="Continue Watching and your progress are removed. My List stays.">
            <button type="button" className={styles.button} disabled={forget.isPending} onClick={() => setAsking("history")}>
              {forget.isSuccess ? "Cleared" : "Clear"}</button></Row>
        </Group>
        {forget.isError && <p className={styles.error} role="alert">{String(forget.error)}</p>}
      </>}
      {section === "Extensions" && <><Services /><ExtensionsPage /></>}
      {settings && section === "Updates" && <Updates {...updates} automatic={toggle("checkUpdates", "Check for updates automatically")} />}
      {section === "About" && <About version={updates.state?.current} />}
    </div>
    {asking === "taste" && <ConfirmDialog title="Start over?" confirmLabel="Start over"
      description="Lighthouse forgets your favorites and what it learned from your viewing. My List and your history stay."
      close={() => setAsking(undefined)} confirm={() => reset.mutate()} />}
    {asking === "history" && <ConfirmDialog title="Clear viewing history?" confirmLabel="Clear history"
      description="Your progress in every title is removed. This cannot be undone."
      close={() => setAsking(undefined)} confirm={() => forget.mutate()} />}
  </main>;
}

function Volume({ value, save }: { value: number; save: (value: number) => void }) {
  const [level, setLevel] = useState(value);
  useEffect(() => setLevel(value), [value]);
  return <Row name="Volume" note="Used when a video starts."><div className={styles.range}>
    <Slider.Root className={styles.slider} value={[level]} max={100} step={1} onValueChange={([next]) => setLevel(next ?? level)}
      onValueCommit={([next]) => { if (next !== undefined && next !== value) save(next); }}>
      <Slider.Track className={styles.track}><Slider.Range className={styles.filled} /></Slider.Track>
      <Slider.Thumb className={styles.thumb} aria-label="Volume" /></Slider.Root>
    <output>{Math.round(level)}%</output></div></Row>;
}

const LIFT: Record<string, number> = { low: 10, high: 58 };

function SubtitleLook() {
  const client = useQueryClient();
  const look = useQuery({ queryKey: ["playerAppearance"], queryFn: () => invoke<PlayerAppearance>("player_appearance", { change: null }) }).data;
  const change = useMutation({
    mutationFn: (next: PlayerAppearance) => invoke("player_appearance", { change: next }),
    onMutate: (next) => { client.setQueryData(["playerAppearance"], next); },
    onError: () => { void client.invalidateQueries({ queryKey: ["playerAppearance"] }); },
  });
  if (!look) return null;
  const set = (next: Partial<PlayerAppearance>) => change.mutate({ ...look, ...next });
  return <>
    <Group title="Subtitle style">
      <div className={styles.preview} aria-hidden="true">{(["We made it to the lighthouse.", "وصلنا إلى المنارة أخيرًا."] as const).map((line, index) =>
        <div key={line} className={styles.scene} style={{ paddingBottom: LIFT[look.subtitlePosition] ?? 26 }}>
          <p dir={index ? "rtl" : "ltr"} style={subtitleStyle(look)}>{line}</p></div>)}</div>
      {SUBTITLE_CHOICES.map(({ key, label, options }) => {
        const value = String(look[key]);
        return <Row key={key} name={label}><GlassSelect quiet label={label} value={value}
          options={options.some(([id]) => id === value) ? options : [...options, [value, "Custom"]]}
          onChange={(next) => set({ [key]: typeof look[key] === "number" ? Number(next) : next })} /></Row>;
      })}
      <Row name="Keep the design of styled subtitles" note="Anime often places signs and songs with care. Turn this off to use your own style everywhere.">
        <input type="checkbox" role="switch" className={styles.switch} aria-label="Keep the design of styled subtitles" checked={look.subtitleStyles}
          onChange={(event) => set({ subtitleStyles: event.target.checked })} /></Row>
    </Group>
    {change.isError && <p className={styles.error} role="alert">{String(change.error)}</p>}
  </>;
}

const services = {
  tmdb: { name: "TMDB", on: "Catalogs, artwork and details come straight from TMDB.",
    off: "Connect directly with your own API key or read access token from themoviedb.org." },
  openSubtitles: { name: "OpenSubtitles", on: "Subtitles come straight from OpenSubtitles.com.",
    off: "Connect with your own API key from opensubtitles.com. Subtitle extensions work without it, too." },
} as const;

function Services() {
  const client = useQueryClient();
  const list = useQuery({ queryKey: ["services"], queryFn: () => invoke<ServiceState[]>("services") });
  const [open, setOpen] = useState<ServiceState["service"]>();
  const [key, setKey] = useState("");
  const change = useMutation({
    mutationFn: (request: { service: ServiceState["service"]; key: string | null }) => invoke("service_connect", request),
    onSuccess: () => { setOpen(undefined); setKey(""); },
    onSettled: () => { void client.invalidateQueries({ queryKey: ["services"] }); },
  });
  return <Group title="Connected services">{list.data?.map(({ service, connected, included }) => {
    const { name, on, off } = services[service];
    const mine = change.variables?.service === service;
    return <div key={service} className={styles.row}><div className={styles.text} style={open === service ? { flex: 1 } : undefined}>{name}
      <small>{connected ? on : off}</small>
      {open === service && <form className={styles.connect} onSubmit={(event) => { event.preventDefault(); change.mutate({ service, key }); }}>
        <input type="password" autoFocus autoComplete="off" spellCheck={false} maxLength={2048} value={key} placeholder="API key" aria-label={`${name} API key`}
          onChange={(event) => setKey(event.target.value)} />
        <button className={styles.button} data-primary="true" disabled={change.isPending || !key.trim()}>{change.isPending ? "Checking" : "Connect"}</button>
      </form>}
      {mine && change.isError && <small role="alert" style={{ color: "#ffacba" }}>{String(change.error)}</small>}</div>
      {connected && included ? <span className={styles.text}>Included</span>
        : <button type="button" className={styles.button} disabled={change.isPending} onClick={() => {
          change.reset(); setKey("");
          if (connected) change.mutate({ service, key: null }); else setOpen(open === service ? undefined : service);
        }}>{connected ? "Disconnect" : open === service ? "Cancel" : "Connect"}</button>}</div>;
  })}</Group>;
}

function useUpdates() {
  const client = useQueryClient();
  const state = useQuery({ queryKey: ["updates"], queryFn: () => invoke<UpdateState>("update_state"), staleTime: Infinity });
  const [progress, setProgress] = useState<{ received: number; total: number | null }>();
  useEffect(() => {
    const listeners = [listen<UpdateState>("update-state", ({ payload }) => client.setQueryData(["updates"], payload)),
      listen<{ received: number; total: number | null }>("update-progress", ({ payload }) => setProgress(payload))];
    return () => { for (const listener of listeners) void listener.then((remove) => remove()); };
  }, [client]);
  const check = useMutation({ mutationFn: () => invoke<UpdateState>("update_check"),
    onSuccess: (next) => { client.setQueryData(["updates"], next); } });
  const install = useMutation({ mutationFn: () => invoke("update_install"), onSettled: () => setProgress(undefined) });
  return { state: state.data, progress, check, install };
}

function Updates({ state, progress, check, install, automatic }: ReturnType<typeof useUpdates> & { automatic: ReactNode }) {
  if (!state) return null;
  const { available } = state;
  const share = progress?.total ? Math.min(1, progress.received / progress.total) : undefined;
  return <>
    <Group>
      <Row name={available ? `Lighthouse ${available.version} is available` : `Lighthouse ${state.current}`}
        note={!state.configured ? "This build has no update channel yet." : available ? `You have ${state.current}.`
          : check.isSuccess ? "You have the latest version." : state.updatedFrom ? `Updated from ${state.updatedFrom}.` : undefined}>
        {state.configured && (available
          ? <button type="button" className={styles.button} data-primary="true" disabled={install.isPending} onClick={() => install.mutate()}>
              {install.isPending ? share === 1 ? "Installing" : "Downloading" : "Update and restart"}</button>
          : <button type="button" className={styles.button} disabled={check.isPending} onClick={() => check.mutate()}>{check.isPending ? "Checking" : "Check now"}</button>)}
      </Row>
      {install.isPending && <div className={styles.block}><div className={styles.progress} style={{ margin: 0 }} role="progressbar" aria-label="Download"
        aria-valuenow={share === undefined ? undefined : Math.round(share * 100)}><i style={{ width: `${(share ?? 0) * 100}%` }} /></div></div>}
      {available?.notes && <div className={styles.block} style={{ whiteSpace: "pre-line" }}>{available.notes}</div>}
      {state.configured && automatic}
    </Group>
    {state.failed && !install.isPending && <p className={styles.error} role="status">Version {state.failed} was not installed. Nothing was lost; you can try again.</p>}
    {(check.isError || install.isError) && <p className={styles.error} role="alert">{String(install.error ?? check.error)}</p>}
    <p className={styles.note}>Your library, history and settings stay when Lighthouse is updated. A copy is made before each update.</p>
  </>;
}

function About({ version }: { version: string | undefined }) {
  const licenses = useQuery({ queryKey: ["licenses"], queryFn: () => invoke<string[]>("license_overview") });
  return <>
    <Group><div className={styles.about}><span style={{ fontSize: 30 }}><Brand mark /></span>
      <div><strong>Lighthouse</strong><p>{version ? `Version ${version} for Windows` : "For Windows"}</p></div></div></Group>
    <Group title="Sources"><div className={styles.block}><dl className={styles.credits}>
      <div><dt>TMDB</dt><dd>This application uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.</dd></div>
      <div><dt>OpenSubtitles</dt><dd>Subtitles from opensubtitles.com. Lighthouse asks with the title’s public ID and the name of the video file when you press Play. You can switch this off under Extensions.</dd></div>
      <div><dt>TVmaze</dt><dd>Episode guides from tvmaze.com, CC BY-SA 4.0. Used when your catalogs have no episode list or pictures.</dd></div>
      <div><dt>Wikidata</dt><dd>The films and shows of actors and directors, from wikidata.org, CC0. The name you search for or choose is sent there.</dd></div>
      <div><dt>Kitsu</dt><dd>Anime catalogs through the community Kitsu extension.</dd></div>
    </dl></div></Group>
    <Group title="Licenses"><div className={styles.block}>
      <p style={{ margin: "0 0 10px" }}>Playback uses libmpv and FFmpeg under the LGPL 3.0; their library is a separate file you may replace. Geist, Inter and Noto Sans Arabic use the SIL Open Font License 1.1.</p>
      <details><summary>Open-source components</summary>
        {licenses.isError && <p role="alert">Could not load license information.</p>}
        {licenses.data && <ul>{licenses.data.map((line) => <li key={line}>{line}</li>)}</ul>}</details>
    </div></Group>
  </>;
}
