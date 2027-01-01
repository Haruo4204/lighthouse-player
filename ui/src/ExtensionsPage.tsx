import { useRef, useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import { invoke } from "@tauri-apps/api/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ChevronDown } from "lucide-react";
import type { ExtensionCatalog } from "./types/generated/ExtensionCatalog";
import type { ExtensionPreview } from "./types/generated/ExtensionPreview";
import { ConfirmDialog } from "./ConfirmDialog";
import { extensionProviders, normalizeManifestAddress } from "./extensionProviders";
import look from "./Settings.module.css";
import styles from "./Workspace.module.css";

type Request = { command: string; args: Record<string, unknown> };

/** The Extensions section of Settings. */
export function ExtensionsPage() {
  const client = useQueryClient();
  const manifestField = useRef<HTMLInputElement>(null);
  const [address, setAddress] = useState("");
  const [openId, setOpenId] = useState<string>();
  const [titleId, setTitleId] = useState("");
  const [preview, setPreview] = useState<ExtensionPreview>();
  const [intent, setIntent] = useState<"install" | "update">("install");
  const [confirmation, setConfirmation] = useState<{ title: string; description: string; label: string; request: Request }>();
  const [notice, setNotice] = useState("");
  const [copied, setCopied] = useState("");
  const catalog = useQuery({ queryKey: ["extensions"], queryFn: () => invoke<ExtensionCatalog>("extensions_list") });
  const review = useMutation({
    mutationFn: ({ command, args }: Request) => invoke<ExtensionPreview>(command, args),
    onSuccess: (result) => { setPreview(result); setNotice(""); },
    onError: (error) => setNotice(String(error)),
  });
  const change = useMutation({
    mutationFn: ({ command, args }: Request) => invoke(command, args),
    onSuccess: async (_, request) => {
      setPreview(undefined);
      setNotice("");
      if (request.command === "extension_confirm" && intent === "install") setAddress("");
      await Promise.all(["extensions", "home", "browse", "search"].map((key) =>
        client.invalidateQueries({ queryKey: [key] })));
    },
    onError: (error) => { setPreview(undefined); setNotice(String(error)); },
  });
  const check = useMutation({
    mutationFn: ({ id, titleId }: { id: string; titleId: string }) => invoke<string>("extension_check_sources", { id, titleId }),
    onSettled: () => { void client.invalidateQueries({ queryKey: ["extensions"] }); },
  });
  const pending = review.isPending || change.isPending;
  function start(command: string, args: Record<string, unknown>, next: typeof intent = "install") {
    setNotice("");
    setIntent(next);
    review.mutate({ command, args });
  }

  return <>
    {notice && <p className={look.error} role="alert">{notice}</p>}
    {catalog.isError && <p className={look.error} role="alert">{String(catalog.error)}</p>}
    <section className={look.group}><h2>Installed</h2><div className={look.card}>
      {catalog.isPending && <p className={look.block} role="status">Loading extensions</p>}
      {catalog.data?.installed.length === 0 && <p className={look.block}>No extensions installed.</p>}
      {catalog.data?.installed.map((item) => <article key={item.id} className={look.extension}>
        <button type="button" className={look.extensionHead} aria-expanded={openId === item.id} onClick={() => {
          check.reset();
          setTitleId("");
          setOpenId(openId === item.id ? undefined : item.id);
        }}><span className={look.text}>{item.name}<small>{[item.health, item.version].filter(Boolean).join(" · ")}</small></span>
          <ChevronDown size={17} aria-hidden="true" /></button>
        <input type="checkbox" role="switch" className={look.switch} aria-label={`Use ${item.name}`} checked={item.enabled} disabled={pending} onChange={() => {
          const request = { command: "extension_set_enabled", args: { id: item.id, enabled: !item.enabled, confirmRisk: !item.enabled } };
          if (item.enabled) change.mutate(request);
          else setConfirmation({
            title: `Enable ${item.name}?`, description: item.warnings.join(". ") || "This allows the extension to answer catalog and playback requests.",
            label: "Enable", request,
          });
        }} />
        {openId === item.id && <div className={look.extensionMore}>
          {item.host && <p>{item.host}</p>}
          {item.warnings.map((warning) => <p key={warning}>{warning}</p>)}
          <div className={look.buttons}>
            <button type="button" className={look.button} disabled={pending} onClick={() => start("extension_preview_update", { id: item.id }, "update")}>Check for updates</button>
            <button type="button" className={look.button} disabled={pending} onClick={() => setConfirmation({
              title: `Remove ${item.name}?`, description: "Its catalogs and playback sources will no longer be available.",
              label: "Remove", request: { command: "extension_remove", args: { id: item.id } },
            })}>Remove</button>
          </div>
          {item.enabled && <form className={look.connect} onSubmit={(event) => { event.preventDefault(); check.mutate({ id: item.id, titleId }); }}>
            <input value={titleId} onChange={(event) => setTitleId(event.target.value)} aria-label="IMDb title ID"
              maxLength={48} placeholder="Test sources with an IMDb ID, such as tt1234567" spellCheck={false} />
            <button className={look.button} disabled={check.isPending || !titleId.trim()}>Test</button></form>}
          {check.variables?.id === item.id && <p role="status">{check.isPending ? "Checking" : check.isError ? String(check.error) : check.data}</p>}
        </div>}
      </article>)}
    </div></section>
    {!!catalog.data?.suggested.length && <section className={look.group}><h2>Suggested</h2><div className={look.card}>
      {catalog.data.suggested.map((item) => <div key={item.id} className={look.row}>
        <div className={look.text}>{item.name}<small>{item.description ?? item.host}</small></div>
        <div className={look.buttons}>
          <button type="button" className={look.button} disabled={pending} onClick={() => change.mutate({ command: "extension_dismiss", args: { id: item.id } })}>Dismiss</button>
          <button type="button" className={look.button} disabled={pending} onClick={() => start("extension_preview", { suggestion: item.id })}>Add</button>
        </div></div>)}</div></section>}
    <section className={look.group}><h2>Add an extension</h2><div className={look.card}>
      <div className={look.block}><form className={look.connect} style={{ margin: 0 }} onSubmit={(event) => {
        event.preventDefault();
        start("extension_preview", { address: normalizeManifestAddress(address) });
      }}><input ref={manifestField} value={address} onChange={(event) => setAddress(event.target.value)} aria-label="Manifest address"
          placeholder="Manifest address, https://…" maxLength={4096} spellCheck={false} autoComplete="off" />
        <button className={look.button} data-primary="true" disabled={pending || !address.trim()}>Add</button></form></div>
      {extensionProviders.filter(provider =>
        !catalog.data?.installed.some(item => item.id === provider.id)).map((provider) => <div key={provider.name} className={look.row}>
        <div className={look.text}>{provider.name}<small>{provider.description}</small></div>
        <div className={look.buttons}>
          {provider.publicManifest && <button type="button" className={look.button} disabled={pending}
            onClick={() => start("extension_preview", { address: provider.publicManifest })}>Add</button>}
          {provider.setup !== provider.publicManifest && <button type="button" className={look.button} title={provider.setup} onClick={() => {
              void navigator.clipboard.writeText(provider.setup)
                .then(() => { setCopied(provider.name); manifestField.current?.focus({ preventScroll: true }); })
                .catch(() => setNotice("Could not copy the setup address."));
            }}>{copied === provider.name ? "Copied" : "Copy setup address"}</button>}
        </div>
      </div>)}
    </div></section>
    <p className={look.note}>Peer-to-peer sources connect directly to other people during playback, who can see your internet address.</p>
    {preview && <Dialog.Root open onOpenChange={(value) => { if (!value && !pending) setPreview(undefined); }}>
      <Dialog.Portal><Dialog.Overlay className={styles.overlay} />
        <Dialog.Content className={styles.dialog}>
          <Dialog.Title>{preview.localGrant ? "Allow local network access?" : preview.name ?? "Extension preview"}</Dialog.Title>
          <Dialog.Description>{[preview.host, preview.version].filter(Boolean).join(" · ")}</Dialog.Description>
          {preview.resources.length > 0 && <p>Capabilities: {preview.resources.join(", ")}</p>}
          {preview.replacement && <p>This replaces an installed extension with the same ID from a different host.</p>}
          {preview.warnings.length > 0 && <ul>{preview.warnings.map((warning) => <li key={warning}>{warning}</li>)}</ul>}
          {notice && <p role="alert" className={styles.error}>{notice}</p>}
          <div className={styles.actions}><Dialog.Close className={styles.button} disabled={pending}>Cancel</Dialog.Close>
            <button className={`${styles.button} ${styles.primary}`} disabled={pending} onClick={() => {
              if (preview.localGrant) review.mutate({ command: "extension_grant", args: { ticket: preview.ticket } });
              else change.mutate({ command: "extension_confirm", args: { ticket: preview.ticket, replacement: preview.replacement } });
            }}>{preview.localGrant ? "Allow and preview" : preview.replacement ? "Replace extension" : intent === "update" ? "Apply update" : "Install extension"}</button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>}
    {confirmation && <ConfirmDialog title={confirmation.title} description={confirmation.description}
      close={() => setConfirmation(undefined)} confirmLabel={confirmation.label} confirm={() => change.mutate(confirmation.request)} />}
  </>;
}
