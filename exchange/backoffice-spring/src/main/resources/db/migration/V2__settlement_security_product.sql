-- V2: Settlement, position tracking, product master, security tables
-- Depends on: V1__wallet_ledger_outbox.sql

-- ── Position tracking ───────────────────────────────────────────────────────

CREATE TABLE positions (
    account_id    BIGINT       NOT NULL,
    symbol        VARCHAR(12)  NOT NULL,
    quantity      BIGINT       NOT NULL DEFAULT 0,
    avg_cost      BIGINT       NOT NULL DEFAULT 0,
    version       BIGINT       NOT NULL DEFAULT 0,
    updated_at    TIMESTAMPTZ  NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, symbol),
    CHECK (quantity >= 0)
);

COMMENT ON TABLE positions IS 'Tracks share positions per account per symbol. Uses pessimistic locking for safe concurrent updates.';

-- ── Settlement journal ──────────────────────────────────────────────────────

CREATE TABLE settlement_journal (
    id                  BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    execution_id        BIGINT       NOT NULL UNIQUE,
    buyer_account_id    BIGINT       NOT NULL,
    seller_account_id   BIGINT       NOT NULL,
    symbol              VARCHAR(12)  NOT NULL,
    price               BIGINT       NOT NULL,
    quantity            BIGINT       NOT NULL,
    total_amount        BIGINT       NOT NULL,
    fee_amount          BIGINT       NOT NULL DEFAULT 0,
    status              VARCHAR(32)  NOT NULL DEFAULT 'SETTLED',
    settled_at          TIMESTAMPTZ  NOT NULL DEFAULT now()
);

CREATE INDEX settlement_journal_buyer_idx
    ON settlement_journal(buyer_account_id, settled_at);

CREATE INDEX settlement_journal_seller_idx
    ON settlement_journal(seller_account_id, settled_at);

COMMENT ON TABLE settlement_journal IS 'Immutable record of settled executions. execution_id is unique to ensure idempotent settlement.';

-- ── Fee schedule ────────────────────────────────────────────────────────────

CREATE TABLE fee_schedule (
    id              BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    fee_type        VARCHAR(32)  NOT NULL,
    symbol          VARCHAR(12),
    rate_bps        INT          NOT NULL DEFAULT 0,
    min_fee         BIGINT       NOT NULL DEFAULT 0,
    max_fee         BIGINT       NOT NULL DEFAULT 0,
    effective_from  DATE         NOT NULL DEFAULT CURRENT_DATE,
    effective_to    DATE,
    UNIQUE (fee_type, symbol, effective_from)
);

COMMENT ON COLUMN fee_schedule.rate_bps IS 'Fee rate in basis points (1 bps = 0.01%). E.g., 10 bps = 0.1%.';

INSERT INTO fee_schedule (fee_type, symbol, rate_bps, min_fee, max_fee)
VALUES ('TRADING', NULL, 10, 1000, 10000000);

-- ── Product master ──────────────────────────────────────────────────────────

CREATE TABLE product_master (
    symbol          VARCHAR(12)  PRIMARY KEY,
    name            VARCHAR(128) NOT NULL,
    currency        VARCHAR(12)  NOT NULL DEFAULT 'USD',
    tick_size       BIGINT       NOT NULL DEFAULT 1,
    lot_size        BIGINT       NOT NULL DEFAULT 1,
    price_scale     INT          NOT NULL DEFAULT 4,
    status          VARCHAR(16)  NOT NULL DEFAULT 'ACTIVE',
    trading_start   TIME         NOT NULL DEFAULT '09:30',
    trading_end     TIME         NOT NULL DEFAULT '16:00',
    created_at      TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CHECK (status IN ('ACTIVE', 'HALTED', 'DELISTED'))
);

COMMENT ON TABLE product_master IS 'Registry of tradable instruments with tick/lot sizes and trading hours.';

INSERT INTO product_master (symbol, name, currency, tick_size, lot_size, price_scale)
VALUES
    ('AAPL', 'Apple Inc.', 'USD', 100, 1, 4),
    ('GOOGL', 'Alphabet Inc.', 'USD', 100, 1, 4),
    ('MSFT', 'Microsoft Corp.', 'USD', 100, 1, 4),
    ('AMZN', 'Amazon.com Inc.', 'USD', 100, 1, 4),
    ('TSLA', 'Tesla Inc.', 'USD', 100, 1, 4);

-- ── Account / User tables ───────────────────────────────────────────────────

CREATE TABLE accounts (
    id              BIGINT       PRIMARY KEY,
    username        VARCHAR(64)  NOT NULL UNIQUE,
    password_hash   VARCHAR(256) NOT NULL,
    email           VARCHAR(128),
    roles           VARCHAR(128) NOT NULL DEFAULT 'ROLE_TRADER',
    status          VARCHAR(16)  NOT NULL DEFAULT 'ACTIVE',
    kyc_status      VARCHAR(16)  NOT NULL DEFAULT 'PENDING',
    created_at      TIMESTAMPTZ  NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CHECK (status IN ('ACTIVE', 'SUSPENDED', 'CLOSED')),
    CHECK (kyc_status IN ('PENDING', 'APPROVED', 'REJECTED'))
);

CREATE INDEX accounts_username_idx ON accounts(username);

-- ── Audit log ───────────────────────────────────────────────────────────────

CREATE TABLE audit_log (
    id              BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id      BIGINT,
    action          VARCHAR(64)  NOT NULL,
    resource        VARCHAR(128) NOT NULL,
    ip_address      VARCHAR(45),
    user_agent      VARCHAR(256),
    details         JSONB,
    created_at      TIMESTAMPTZ  NOT NULL DEFAULT now()
);

CREATE INDEX audit_log_account_time_idx
    ON audit_log(account_id, created_at);

CREATE INDEX audit_log_action_time_idx
    ON audit_log(action, created_at);

-- ── Refresh tokens ──────────────────────────────────────────────────────────

CREATE TABLE refresh_tokens (
    id              UUID         PRIMARY KEY,
    account_id      BIGINT       NOT NULL REFERENCES accounts(id),
    token_hash      VARCHAR(256) NOT NULL UNIQUE,
    expires_at      TIMESTAMPTZ  NOT NULL,
    revoked         BOOLEAN      NOT NULL DEFAULT FALSE,
    created_at      TIMESTAMPTZ  NOT NULL DEFAULT now()
);

CREATE INDEX refresh_tokens_account_idx ON refresh_tokens(account_id);

-- ── Optimized indexes for pessimistic lock queries ──────────────────────────

-- Partial index for unpublished outbox events (improves SKIP LOCKED batch queries)
-- Already exists in V1 but adding a covering index for the publisher query
CREATE INDEX CONCURRENTLY IF NOT EXISTS outbox_events_publish_batch_idx
    ON outbox_events(created_at)
    INCLUDE (id, aggregate_id, event_type, payload)
    WHERE published_at IS NULL;

-- Index for ledger queries by account (used by paginated ledger endpoint)
CREATE INDEX IF NOT EXISTS ledger_entries_account_type_idx
    ON ledger_entries(account_id, entry_type, created_at DESC);
