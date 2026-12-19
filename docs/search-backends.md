# Search backends

Per index, same GraphQL/MCP interface (`search<Index>(query, filter, limit,
offset, vector)` → hits with `score` + `node`):

```yaml
search_indexes:
  - name: materials_search
    index: materials
    type: materials
    backend: pgroonga        # elasticsearch (default) | pgroonga | pgvector | hybrid
    search_column: search_doc
    vector_column: embedding # pgvector/hybrid only
    searchable_fields: [mat_no, name, status]
```

- **elasticsearch**: original path; engine returns IDs, documents load from PG.
- **pgroonga**: `search_doc &@~ query` + `pgroonga_score(tableoid, ctid)`
  ordering, CJK tokenisation via the PGroonga index. No ES service needed.
  Integrated from upstream branch `feat/pgroonga-search-backend`
  (460k-row benchmark: PGroonga ~13% faster than ES through GraphQL —
  docs/benchmarks/es-vs-pgroonga-2026-08-20.md).
- **pgvector**: cosine distance over `vector_column`; pass the query
  embedding as `vector: "[0.1, ...]"` (JSON array). Score = 1 - distance.
- **hybrid**: Reciprocal Rank Fusion (k=60) of PGroonga keyword rank and
  pgvector rank; without a `vector` argument it degrades to keyword-only.

Index DDL for pgroonga/pgvector is included in `morphis migration-draft`
output for review; Morphis never applies it automatically.
