import { useMemo, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useQuery } from "@tanstack/react-query";
import type { BrowsePage } from "./types/generated/BrowsePage";
import type { HomeCard } from "./types/generated/HomeCard";
import { withoutTwins } from "./homeArtwork";

/** Titles that match a name. The search bar and the results page share the answers. */
export function useTitleSearch(term: string, wanted: boolean, sample?: HomeCard[]) {
  const enabled = wanted && !!term && !sample;
  const results = useQuery({
    queryKey: ["search", term],
    enabled,
    staleTime: 60_000,
    queryFn: () => invoke<BrowsePage>("search_titles", { query: term }),
  });
  // Saved titles show at once, and again as each catalog answers.
  const quick = useQuery({
    queryKey: ["search", "saved", term],
    enabled,
    queryFn: () => invoke<BrowsePage>("search_titles", { query: term, saved: true }),
    refetchInterval: results.isFetching ? 700 : false,
    gcTime: 60_000,
  });
  // Titles that arrive later go below the ones already on screen.
  const listed = useRef<{ term: string; order: Map<string, number> }>({ term: "", order: new Map() });
  const cards = useMemo(() => {
    if (sample) return term ? sample.filter((card) => card.title.toLowerCase().includes(term.toLowerCase())) : [];
    if (listed.current.term !== term) listed.current = { term, order: new Map() };
    const order = listed.current.order;
    const found = [...results.data?.cards ?? quick.data?.cards ?? []];
    for (const card of found) if (!order.has(card.id)) order.set(card.id, order.size);
    return withoutTwins(found.sort((a, b) => (order.get(a.id) ?? 0) - (order.get(b.id) ?? 0)));
  }, [term, sample, results.data, quick.data]);
  return { cards, results };
}
