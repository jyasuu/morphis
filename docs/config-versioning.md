# Config & schema versioning

- `schema_version: 1` at the top of config.yaml. Missing = legacy format,
  accepted with a warning; higher than supported = startup error.
- Morphis-owned tables (`morphis.change_requests`, `morphis.audit_log`,
  `morphis.semantic_definitions`) are managed by sqlx migrations:
  `morphis migrate`. Startup warns if the DB is ahead/behind. Without
  migrate, audit events stay in the log only (one warning, then silent)
  and the semantic database store is unavailable.
- User schemas are **not** owned by Morphis. `morphis drift` reports the
  detected migration tool/version (`_sqlx_migrations`, Flyway, Atlas) and
  config-vs-database drift (missing table/column, type mismatch), exiting 1
  on drift — suitable for CI. Startup also logs drift warnings.
- `morphis migration-draft` prints non-destructive SQL (CREATE/ADD COLUMN
  IF NOT EXISTS, search indexes) for human review. It is never auto-applied.
