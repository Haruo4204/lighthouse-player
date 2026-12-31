import type { Ref } from "react";
import styles from "./Brand.module.css";

/** The mark and the name. Sized in em, so the intro and the header show the same drawing. */
export function Brand({ className, ref, mark = false }: { className?: string | undefined; ref?: Ref<HTMLDivElement>; mark?: boolean }) {
  return <div ref={ref} className={`${styles.brand} ${className ?? ""}`} data-brand role="img" aria-label="Lighthouse">
    <svg viewBox="0 0 96 96" aria-hidden="true">
      <defs><linearGradient id="brand-beam" gradientUnits="userSpaceOnUse" x1="45" y1="0" x2="88" y2="0">
        <stop offset="0" stopColor="#ffc877" /><stop offset="1" stopColor="#ffc877" stopOpacity=".3" /></linearGradient></defs>
      <g fill="#f4f6fa" stroke="#f4f6fa" strokeWidth="3" strokeLinejoin="round">
        <path d="M16 27.5 25 13.5h14l9 14Z" /><path d="M23.6 54h16.8l1.8 11.5L22 71.5Z" /><path d="m21 79 21.9-6.4 2.6 12.9h-27Z" />
      </g>
      <path data-lamp d="M25.5 34h13v12h-13z" fill="#ffc877" stroke="#ffc877" strokeWidth="2" strokeLinejoin="round" />
      <path data-beam fill="url(#brand-beam)" d="M45.6 34.76 85.6 23.56A1.5 1.5 0 0 1 87.5 25v30a1.5 1.5 0 0 1-1.9 1.44l-40-11.2a1.5 1.5 0 0 1-1.1-1.44v-7.6a1.5 1.5 0 0 1 1.1-1.44Z" />
    </svg>
    {!mark && <span>Lighthouse</span>}
  </div>;
}
