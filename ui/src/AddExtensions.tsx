import { useQuery } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import type { ExtensionCatalog } from "./types/generated/ExtensionCatalog";

/** Nothing can fill the app yet. */
export function useNoExtensions() {
  return useQuery({ queryKey: ["extensions"], queryFn: () => invoke<ExtensionCatalog>("extensions_list") }).data?.installed.length === 0;
}

export const addExtensionsNote = "No extensions are enabled in this profile. You can add or enable one in Settings.";
