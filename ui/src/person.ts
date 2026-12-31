import { invoke } from "@tauri-apps/api/core";
import { useQuery } from "@tanstack/react-query";
import type { PersonPage } from "./types/generated/PersonPage";

/** Someone who works on films and shows, and one title they are credited on. */
export type PersonLink = { name: string; title: string };

/** Pass a title when the name comes from its details; without one, the words may not be a name at all. */
export function usePerson(name: string, wanted: boolean, title?: string) {
  return useQuery({
    queryKey: ["search", "person", name.toLowerCase(), title ?? ""],
    enabled: wanted && name.length > 2,
    staleTime: 60 * 60_000,
    queryFn: () => invoke<PersonPage | null>("person_titles", { name, title: title ?? null }),
  });
}
