-- Data-change webhook subscriptions and deliveries (docs/webhooks.md).
-- subscription_id is TEXT, not a foreign key: config-declared subscriptions
-- live in config (`config:<name>`), API-created ones in the table below,
-- and both produce delivery rows.

CREATE TABLE IF NOT EXISTS morphis.webhook_subscriptions (
    id              UUID PRIMARY KEY,
    -- Owner identity snapshot: subject + tenant scope the subscription,
    -- identity holds only the allowlisted headers row filters read.
    owner_subject   TEXT NOT NULL,
    owner_tenant    TEXT NOT NULL DEFAULT '',
    owner_identity  JSONB NOT NULL DEFAULT '{}'::jsonb,
    url             TEXT NOT NULL,
    -- HMAC signing secret. Needed in plaintext to sign; protect the
    -- database accordingly. Never returned by the API after creation.
    secret          TEXT NOT NULL,
    tables          JSONB NOT NULL DEFAULT '[]'::jsonb,
    operations      JSONB NOT NULL DEFAULT '[]'::jsonb,
    include_row     BOOLEAN NOT NULL DEFAULT true,
    enabled         BOOLEAN NOT NULL DEFAULT true,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS webhook_subscriptions_owner_idx
    ON morphis.webhook_subscriptions (owner_subject, owner_tenant);

CREATE TABLE IF NOT EXISTS morphis.webhook_deliveries (
    id              UUID PRIMARY KEY,
    subscription_id TEXT NOT NULL,
    -- Denormalised owner scope so delivery queries never join (and config
    -- subscriptions, which have no row, still record an owner).
    owner_subject   TEXT NOT NULL,
    owner_tenant    TEXT NOT NULL DEFAULT '',
    event_id        UUID NOT NULL,
    table_name      TEXT NOT NULL,
    operation       TEXT NOT NULL,
    -- Exact request body bytes (as text) so retries send identical,
    -- identically-signed payloads. Contains the subscriber-scoped,
    -- redacted row images.
    payload         TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending','delivering','delivered','dead','cancelled')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_status_code INTEGER,
    last_error      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at    TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS webhook_deliveries_due_idx
    ON morphis.webhook_deliveries (status, next_attempt_at);
CREATE INDEX IF NOT EXISTS webhook_deliveries_owner_idx
    ON morphis.webhook_deliveries (owner_subject, owner_tenant, created_at DESC);
CREATE INDEX IF NOT EXISTS webhook_deliveries_subscription_idx
    ON morphis.webhook_deliveries (subscription_id, created_at DESC);
