import { useEffect, useRef, useState } from "react";

export const disclosureSpring = { type: "spring", stiffness: 292, damping: 24, mass: .95 } as const;

export function useHoverDisclosure(closeAfter = 80) {
  const [hovering, setHovering] = useState(false);
  const closeTimer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(closeTimer.current), []);

  function enter() {
    window.clearTimeout(closeTimer.current);
    setHovering(true);
  }

  function leave() {
    window.clearTimeout(closeTimer.current);
    closeTimer.current = window.setTimeout(() => setHovering(false), closeAfter);
  }

  function dismiss() {
    window.clearTimeout(closeTimer.current);
    setHovering(false);
  }

  return { hovering, enter, leave, dismiss };
}
