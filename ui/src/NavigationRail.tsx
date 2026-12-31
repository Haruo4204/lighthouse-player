import { useRef, useState } from "react";
import type { MotionStyle } from "motion/react";
import { motion } from "motion/react";
import { Bookmark, Film, House, Settings, Sparkles, Tv } from "lucide-react";
import { disclosureSpring, useHoverDisclosure } from "./hoverDisclosure";
import { Glass } from "./glass";
import type { Section } from "./SearchPalette";
import styles from "./Home.module.css";

const sections = [
  { name: "Home", icon: House },
  { name: "Movies", icon: Film },
  { name: "TV Shows", icon: Tv },
  { name: "Anime", icon: Sparkles },
  { name: "Library", icon: Bookmark },
  { name: "Settings", icon: Settings },
] as const;

/** The bar opens under a resting pointer. A click this soon was meant for the icon that was there. */
const SETTLE_MS = 280;

export function NavigationRail({ section, away, navigate, reduced }: {
  section: Section;
  /** Search results are on show, so the current section can be chosen again. */
  away: boolean;
  navigate: (section: Section) => void; reduced: boolean;
}) {
  const hover = useHoverDisclosure(170);
  const opened = useRef(0);
  const [keyboard, setKeyboard] = useState(false);
  const [touch, setTouch] = useState(false);
  const lastPointer = useRef("");
  const buttons = useRef<(HTMLButtonElement | null)[]>([]);
  const expanded = hover.hovering || keyboard || touch;
  const selected = sections.findIndex(({ name }) => name === section);
  const transition = reduced ? { duration: 0 } : disclosureSpring;

  // At rest it holds the current section. The glass springs down from there and the icons follow.
  return <motion.nav className={styles.rail} aria-label="Main navigation" data-expanded={expanded}
    style={{ "--last": sections.length - 1 } as MotionStyle}
    initial={false} animate={{ "--spread": expanded ? sections.length - 1 : 0 }} transition={transition}
    onPointerEnter={(event) => {
      if (event.pointerType !== "mouse") return;
      if (!expanded) opened.current = event.timeStamp;
      hover.enter();
    }}
    onPointerLeave={(event) => { if (event.pointerType === "mouse") hover.leave(); }}
    onPointerDown={(event) => { lastPointer.current = event.pointerType; }}
    onFocus={(event) => { if (event.target.matches(":focus-visible")) setKeyboard(true); }}
    onBlur={(event) => {
      if (!event.currentTarget.contains(event.relatedTarget)) { setKeyboard(false); setTouch(false); }
    }}
    onKeyDown={(event) => {
      const current = buttons.current.indexOf(event.target as HTMLButtonElement);
      if (current < 0) return;
      if (event.key === "Escape" && expanded) {
        event.preventDefault();
        event.stopPropagation();
        buttons.current[selected]?.focus();
        hover.dismiss();
        setKeyboard(false);
        setTouch(false);
        return;
      }
      const direction = { ArrowUp: -1, ArrowLeft: -1, ArrowDown: 1, ArrowRight: 1 }[event.key];
      if (direction === undefined && event.key !== "Home" && event.key !== "End") return;
      event.preventDefault();
      setKeyboard(true);
      const next = event.key === "Home" ? 0 : event.key === "End" ? sections.length - 1
        : (current + (direction ?? 0) + sections.length) % sections.length;
      requestAnimationFrame(() => buttons.current[next]?.focus());
    }}>
    <div aria-hidden="true" className={styles.railGlass}><Glass calm /></div>
    {sections.map(({ name, icon: Icon }, index) => {
      const current = section === name;
      const visible = current || expanded;
      const delay = expanded && !current && !reduced ? index * .022 : 0;
      return <motion.button key={name} ref={(element) => { buttons.current[index] = element; }}
        type="button" aria-label={name} title={name} aria-current={current ? "page" : undefined}
        inert={!visible} tabIndex={visible ? 0 : -1} initial={false}
        animate={{ "--slot": expanded ? index : 0, scale: visible || reduced ? 1 : .62, opacity: visible ? 1 : 0 }}
        transition={{ ...transition, delay, opacity: { duration: reduced ? 0 : .14, delay } }}
        whileTap={reduced ? {} : { scale: .86 }}
        onClick={(event) => {
          const tapped = event.detail > 0 && lastPointer.current !== "mouse";
          if (event.detail > 0 && !tapped && event.timeStamp - opened.current < SETTLE_MS) return;
          if (current && !(away && expanded)) {
            if (tapped) setTouch(!expanded);
            else if (!expanded) setKeyboard(true);
            return;
          }
          navigate(name);
          if (tapped) setTouch(false);
        }}>
        <Icon size={20} strokeWidth={1.75} />
      </motion.button>;
    })}
  </motion.nav>;
}
