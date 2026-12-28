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
- `morphis config-diff <old.yaml> <new.yaml> [--json] [--allow-loosening]`
  compares the API surface two configs expose, for CI gating config changes
  before deploy. `BREAKING`: table/column/relation removed, column type or
  primary key changed, physical table repointed, CRUD operation disabled,
  column newly masked/hidden, row filter added/changed, `nullable` tightened.
  `SECURITY`: access widens — row filter removed, column unmasked, CRUD
  newly enabled, auth disabled, `allow_insecure_identity_headers` turned on.
  Additive changes are `info`. Exit 1 on any breaking finding (and on
  security loosening unless `--allow-loosening`), 2 on usage/load errors;
  both configs are fully validated, so an invalid new config fails here
  instead of at startup. The config file itself, plus `semantic export`,
  is the version-controlled metadata — there is no separate metadata store
  to import/export.
- `morphis doctor [config.yaml] [--json] [--offline] [--strict]` is the
  one-shot read-only health report: config validity, auth posture (the
  fail-closed identity-header rule, reported before boot), disabled or
  inverted guardrail limits, tables with writes enabled but no row
  filters, and — unless `--offline` — database reachability, migration
  compatibility, and drift (missing table/column = error; config-vs-
  database type mismatch such as `float` over `numeric` = downgrade
  warning). Exit 1 on any error (warnings too under `--strict`), 2 on
  usage/load errors. Nothing is written.
