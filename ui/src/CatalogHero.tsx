import { useEffect, useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import { Info } from "lucide-react";
import type { HomeCard } from "./types/generated/HomeCard";
import { artworkUrl } from "./homeArtwork";
import { disclosureSpring } from "./hoverDisclosure";
import styles from "./FeaturedCatalog.module.css";

export function CatalogHero({ card, open, reduced, label, artFailed }: {
  card: HomeCard | undefined;
  open: (card: HomeCard) => void;
  reduced: boolean;
  label: string;
  artFailed: (card: HomeCard) => void;
}) {
  const art = card && card.hasBackdrop ? artworkUrl(card, "landscape") : undefined;
  const [ambient, setAmbient] = useState<{ source: string; image: string }>();

  useEffect(() => {
    if (!art) return;
    const image = new Image();
    image.crossOrigin = "anonymous";
    image.onload = () => {
      const canvas = document.createElement("canvas");
      canvas.width = 160;
      canvas.height = 90;
      const context = canvas.getContext("2d");
      if (!context) return;
      const scale = Math.max(184 / image.naturalWidth, 114 / image.naturalHeight);
      const width = image.naturalWidth * scale;
      const height = image.naturalHeight * scale;
      context.filter = "blur(9px) brightness(.38)";
      context.drawImage(image, (160 - width) / 2, (90 - height) / 2, width, height);
      try {
        setAmbient({ source: art, image: canvas.toDataURL("image/webp", .8) });
      } catch {
        setAmbient(undefined);
      }
    };
    image.onerror = () => setAmbient(undefined);
    image.src = art;
    return () => { image.onload = null; image.onerror = null; };
  }, [art]);

  if (!card) return null;
  const metadata = [card.year, card.genres[0], card.runtimeMinutes ? `${card.runtimeMinutes} min` : null,
    card.rating != null ? `${card.rating.toFixed(1)} / 10` : null].filter(Boolean).join(" · ");
  return <>
    <div className={styles.ambient} aria-hidden="true">
      <AnimatePresence initial={false}>
        {art && ambient && <motion.img key={ambient.source} src={ambient.image} alt=""
          initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }}
          transition={{ duration: reduced ? 0 : .55, ease: "easeInOut" }} />}
      </AnimatePresence>
    </div>
    <section className={styles.hero} aria-label={label}>
      {art && <motion.picture key={art} aria-hidden="true"
        initial={reduced ? false : { clipPath: "inset(7% 2% 0% 2% round 28px)" }}
        animate={{ clipPath: "inset(0% 0% 0% 0% round 24px)" }}
        transition={reduced ? { duration: 0 } : disclosureSpring}>
        <source media="(min-width: 1921px)" srcSet={artworkUrl(card, "stage-wide")} />
        <img src={artworkUrl(card, "stage")} alt="" crossOrigin="anonymous" fetchPriority="high" onError={() => artFailed(card)} />
      </motion.picture>}
      <motion.div key={card.id} className={styles.heroCopy}
        initial={reduced ? false : { y: 34, scale: .97 }}
        animate={{ y: 0, scale: 1 }}
        transition={reduced ? { duration: 0 } : { ...disclosureSpring, delay: .055 }}>
        <h2 dir="auto">{card.title}</h2>
        {metadata && <p>{metadata}</p>}
        <motion.button type="button" onClick={() => open(card)}
          whileHover={reduced ? {} : { scale: 1.06 }} whileTap={reduced ? {} : { scale: .94 }}
          transition={disclosureSpring}><Info size={18} /> Details</motion.button>
      </motion.div>
    </section>
  </>;
}
