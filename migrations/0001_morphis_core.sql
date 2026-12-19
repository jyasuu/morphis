-- Morphis-owned tables live in the `morphis` schema; user schemas are never
-- modified by these migrations.
CREATE SCHEMA IF NOT EXISTS morphis;

CREATE TABLE IF NOT EXISTS morphis.change_requests (
    id              UUID PRIMARY KEY,
    idempotency_key TEXT UNIQUE,
    table_name      TEXT NOT NULL,
    operation       TEXT NOT NULL CHECK (operation IN ('create','update','delete')),
    pk              JSONB NOT NULL DEFAULT '{}'::jsonb,
    changes         JSONB NOT NULL DEFAULT '{}'::jsonb,
    before_row      JSONB,
    after_row       JSONB,
    before_hash     TEXT,
    proposer        TEXT NOT NULL,
    proposer_identity JSONB NOT NULL DEFAULT '{}'::jsonb,
    reason          TEXT,
    status          TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending','approved','rejected','expired','applied','failed')),
    approver        TEXT,
    error           TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ NOT NULL,
    decided_at      TIMESTAMPTZ,
    applied_at      TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS change_requests_status_idx
    ON morphis.change_requests (status, created_at DESC);

CREATE TABLE IF NOT EXISTS morphis.audit_log (
    id         BIGSERIAL PRIMARY KEY,
    ts         TIMESTAMPTZ NOT NULL DEFAULT now(),
    subject    TEXT NOT NULL,
    tool       TEXT NOT NULL,
    operation  TEXT NOT NULL,
    detail     JSONB NOT NULL DEFAULT '{}'::jsonb
);

CREATE TABLE IF NOT EXISTS morphis.semantic_definitions (
    name       TEXT PRIMARY KEY,
    version    INTEGER NOT NULL,
    document   JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
