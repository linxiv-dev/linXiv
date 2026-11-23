import type { Clause, QuerySyntax, QueryWord } from "../types/api";

/** The choice with that value, else the first: a clause outlives the syntax it was made for. */
export function queryWord(words: QueryWord[], value: string): QueryWord | undefined {
  return words.find((w) => w.value === value) ?? words[0];
}

/** The clauses as the source writes them: `<field><term> <operator> <field><term> ...` */
export function buildQuery(clauses: Clause[], syntax: QuerySyntax): string {
  return clauses
    .filter((c) => c.value.trim() !== "")
    .map((c, i) => {
      const term = (queryWord(syntax.fields, c.field)?.text ?? "") + c.value.trim();
      return i === 0 ? term : `${queryWord(syntax.operators, c.operator)?.text ?? ""} ${term}`;
    })
    .join(" ");
}
