import assert from "node:assert/strict";
import { test } from "node:test";

import type { Clause, QuerySyntax } from "../types/api";
import { buildQuery } from "./search.ts";

const SYNTAX: QuerySyntax = {
  fields: [
    { value: "all", label: "All fields", text: "" },
    { value: "ti", label: "Title", text: "ti:" },
  ],
  operators: [
    { value: "AND", label: "AND", text: "AND" },
    { value: "AND NOT", label: "AND NOT", text: "ANDNOT" },
  ],
};

const clause = (operator: string, field: string, value: string): Clause => ({
  operator,
  field,
  value,
  uid: value,
});

test("clauses are written with the syntax's own text", () => {
  const clauses = [clause("AND", "ti", " spin "), clause("AND NOT", "all", "ice"), clause("AND", "ti", " ")];
  assert.equal(buildQuery(clauses, SYNTAX), "ti:spin ANDNOT ice");
});

test("a choice the syntax lacks falls back to its first", () => {
  assert.equal(buildQuery([clause("", "", "a"), clause("XOR", "jr", "b")], SYNTAX), "a AND b");
});
