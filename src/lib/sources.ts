import type { SourceInfo } from "../types/api";

/** The source whose namespace a stored id is in. */
export function sourceOfId(sources: SourceInfo[], id: string): SourceInfo | undefined {
  return sources.find((s) => id.startsWith(s.id_prefix));
}

/** A stored id as its source's own API writes it. */
export function bareId(source: SourceInfo, id: string): string {
  return id.slice(source.id_prefix.length);
}

/** Labels of the sources that pass `can`, as prose: "A", "A or B", "A, B or C". */
export function sourceLabels(
  sources: SourceInfo[],
  can: (s: SourceInfo) => unknown,
  conjunction: "or" | "and" = "or",
): string {
  const labels = sources.filter(can).map((s) => s.label);
  const last = labels.pop() ?? "";
  return labels.length > 0 ? `${labels.join(", ")} ${conjunction} ${last}` : last;
}
