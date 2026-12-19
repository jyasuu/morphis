# Change events (CDC)

Enable in config:
```yaml
events:
  enabled: true
  channel: morphis_changes
  alerts:
    - { table: inventory, column: qty, op: lt, threshold: 10, message: "庫存低於門檻" }
```
Subscribe: `GET /events` (Server-Sent Events). Messages:
`{"kind":"change","event":{...}}` and `{"kind":"alert","message":...,"event":{...}}`.

Canonical NOTIFY payload:
```json
{"table":"inventory","op":"UPDATE","pk":{"id":7},"row":{"id":7,"qty":3},"ts":"..."}
```
Triggers may also send `before` (OLD) and `after` (NEW) row images;
webhook deliveries (docs/webhooks.md) use them for the before/after
payload and per-side row-filter evaluation. Without them, `row` is the
after-image for INSERT/UPDATE and the before-image for DELETE.
Trigger example:
```sql
CREATE OR REPLACE FUNCTION morphis_notify() RETURNS trigger AS $$
BEGIN
  PERFORM pg_notify('morphis_changes', json_build_object(
    'table', TG_TABLE_NAME, 'op', TG_OP,
    'pk', json_build_object('id', COALESCE(NEW.id, OLD.id)),
    'row', row_to_json(COALESCE(NEW, OLD)),
    'before', CASE WHEN TG_OP IN ('UPDATE','DELETE') THEN row_to_json(OLD) END,
    'after',  CASE WHEN TG_OP IN ('INSERT','UPDATE') THEN row_to_json(NEW) END)::text);
  RETURN COALESCE(NEW, OLD);
END $$ LANGUAGE plpgsql;
CREATE TRIGGER inventory_cdc AFTER INSERT OR UPDATE OR DELETE ON inventory
FOR EACH ROW EXECUTE FUNCTION morphis_notify();
```
Legacy `{meta:{event_type},data:{...}}` payloads (db/triggers.sql) are
normalised automatically, as are pgx logical-replication WAL events
(`{"op":"update","schema":"public","table":"inventory","old":{...},"new":{...}}`,
text-encoded values) if an operator bridges `pgx replicate` output onto
the channel — see docs/pgx-integration.md. Begin/commit/truncate frames
are dropped. Note: NOTIFY payloads are capped at 8000 bytes —
send keys, not whole wide rows, for large tables.

Subscribers must carry an identity (JWT or proxy headers); anonymous
subscriptions are rejected. Each subscriber only receives events for
readable tables whose row filters the row satisfies (fail-closed), and
payloads carry only `table`/`op`/`pk` unless `events.include_row: true`
(redacted row included).
