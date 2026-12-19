# 5-minute demo

```bash
docker compose -f docker-compose.demo.yml up --build
```

This starts PostgreSQL with the bundled materials dataset and Morphis in
**read-only mode, no Elasticsearch** (`config.demo.yaml`).

1. Open the GraphQL playground: http://localhost:4000/playground
   ```graphql
   { materialsList(limit: 3) { mat_no name status sizes { size_code } } }
   ```
   Mutations do not exist — read-only mode omits them from the schema.
2. Connect an MCP client to `http://localhost:4000/mcp` (no auth in the demo)
   and ask: *"What tables are available?"* → `discover_tables`, then
   *"Show material M001"* → `get_materials`, *"List active materials"* →
   `list_materials`.
3. Watch the audit log in the app container output: one structured event per
   operation with subject, tool, rows, and duration.
4. Try your own database:
   ```bash
   morphis introspect "postgres://user:pass@host:5432/db" --out config.yaml
   ```
