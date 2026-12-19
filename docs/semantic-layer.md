# Semantic layer format (version 1)

Meaning lives separately from connection settings. Reference from config:
```yaml
semantic_file: semantic.yaml   # relative to the config file
```
```yaml
version: 1
tables:
  materials:
    prompt: "Product catalog of raw materials..."
    common_queries:
      - description: "Find materials by feature"
        tool: graphql
        params: { query: "{ material_featuresList(...) { ... } }" }
    columns:
      mat_no:
        prompt: "Unique material identifier"
        examples: ["M001", "M002"]
```
Rules: semantic values override config when set; unknown tables warn and are
skipped; `version` must equal 1. Tooling:
- `morphis semantic export [config.yaml] > semantic.yaml`
- `morphis semantic import-dbt <dbt.yaml> > semantic.yaml` — subset:
  semantic_models name/description, dimensions/entities → columns,
  measures → common-query hints. Metrics/joins/time-grains are not converted.

## Database store (opt-in)

`morphis semantic export [config.yaml] --store <name>` (and
`import-dbt <file> --store <name> [--config config.yaml]`) additionally
upserts the document into `morphis.semantic_definitions` (run
`morphis migrate` first). The server reads it back **only** when the config
opts in:

```yaml
semantic_store: <name>   # applied over config, after semantic_file
```

Unset (default) the table is never read. A missing row or table at startup
warns and the server continues with the file-based definitions.
