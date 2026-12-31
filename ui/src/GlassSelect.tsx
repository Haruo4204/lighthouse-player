import * as Menu from "@radix-ui/react-dropdown-menu";
import { Check, ChevronDown } from "lucide-react";
import { Glass } from "./glass";
import styles from "./GlassSelect.module.css";

export type Option = readonly [value: string, name: string, note?: string];

/** A menu of choices on Liquid Glass. `quiet` gives the button a plain fill, for forms with many of them. */
export function GlassSelect({ label, value, options, onChange, disabled, quiet = false, showLabel = false, placeholder }: {
  label: string; value: string; options: readonly Option[]; onChange: (value: string) => void;
  disabled?: boolean; quiet?: boolean; showLabel?: boolean; placeholder?: string;
}) {
  const current = options.find(([id]) => id === value)?.[1] ?? placeholder ?? value;
  return <Menu.Root modal={false}>
    <Menu.Trigger className={styles.trigger} data-quiet={quiet} disabled={!!disabled} aria-label={`${label}: ${current}`}>
      {!quiet && <Glass calm />}
      {showLabel && <small>{label}</small>}<span>{current}</span><ChevronDown size={16} aria-hidden="true" />
    </Menu.Trigger>
    <Menu.Portal>
      <Menu.Content className={styles.menu} align={quiet ? "end" : "start"} sideOffset={8} collisionPadding={16} loop>
        <Glass calm />
        <Menu.RadioGroup className={styles.list} value={value} onValueChange={onChange}>
          {options.map(([id, name, note]) => <Menu.RadioItem key={id} value={id} className={styles.item}>
            <Menu.ItemIndicator className={styles.check}><Check size={15} strokeWidth={2.4} /></Menu.ItemIndicator>
            <span>{name}</span>{note && <small>{note}</small>}
          </Menu.RadioItem>)}
        </Menu.RadioGroup>
      </Menu.Content>
    </Menu.Portal>
  </Menu.Root>;
}
