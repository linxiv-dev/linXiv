import { useQuery } from "@tanstack/react-query";
import { listSources } from "../api/sources";
import type { SourceInfo } from "../types/api";

/** The sources are fixed for the life of the server, so one fetch is enough. */
export const SOURCES_QUERY = {
  queryKey: ["sources"],
  queryFn: listSources,
  staleTime: Infinity,
  gcTime: Infinity,
};

const NONE: SourceInfo[] = [];

/** Every paper source and what it can do; empty until loaded. */
export function useSources(): SourceInfo[] {
  return useQuery(SOURCES_QUERY).data ?? NONE;
}
