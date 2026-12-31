import * as Dialog from "@radix-ui/react-dialog";
import styles from "./Workspace.module.css";

export function ConfirmDialog({ title, description, confirmLabel, close, confirm }: {
  title: string; description: string; confirmLabel: string; close: () => void; confirm: () => void;
}) {
  return <Dialog.Root open onOpenChange={(open) => { if (!open) close(); }}>
    <Dialog.Portal><Dialog.Overlay className={styles.overlay} />
      <Dialog.Content className={styles.dialog}>
        <Dialog.Title>{title}</Dialog.Title>
        <Dialog.Description>{description}</Dialog.Description>
        <div className={styles.actions}>
          <Dialog.Close className={styles.button}>Cancel</Dialog.Close>
          <button className={styles.button} onClick={() => { close(); confirm(); }}>{confirmLabel}</button>
        </div>
      </Dialog.Content>
    </Dialog.Portal>
  </Dialog.Root>;
}
