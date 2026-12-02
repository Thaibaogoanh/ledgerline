CREATE TABLE wallet_balances (
    account_id BIGINT NOT NULL,
    currency VARCHAR(12) NOT NULL,
    available BIGINT NOT NULL CHECK (available >= 0),
    reserved BIGINT NOT NULL CHECK (reserved >= 0),
    version BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, currency)
);

CREATE TABLE ledger_entries (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id BIGINT NOT NULL,
    currency VARCHAR(12) NOT NULL,
    entry_type VARCHAR(32) NOT NULL,
    amount BIGINT NOT NULL CHECK (amount > 0),
    reference VARCHAR(128) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX ledger_entries_account_created_idx
    ON ledger_entries(account_id, created_at);

CREATE TABLE daily_risk (
    account_id BIGINT NOT NULL,
    symbol VARCHAR(12) NOT NULL,
    trading_day DATE NOT NULL,
    quantity BIGINT NOT NULL CHECK (quantity >= 0),
    PRIMARY KEY (account_id, symbol, trading_day)
);

CREATE TABLE outbox_events (
    id UUID PRIMARY KEY,
    aggregate_type VARCHAR(64) NOT NULL,
    aggregate_id VARCHAR(128) NOT NULL,
    event_type VARCHAR(128) NOT NULL,
    payload JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    published_at TIMESTAMPTZ
);

CREATE INDEX outbox_events_unpublished_idx
    ON outbox_events(created_at)
    WHERE published_at IS NULL;

CREATE TABLE orders_read_model (
    order_id BIGINT PRIMARY KEY,
    client_order_id VARCHAR(32) NOT NULL,
    account_id BIGINT NOT NULL,
    symbol VARCHAR(12) NOT NULL,
    side VARCHAR(4) NOT NULL,
    price BIGINT NOT NULL,
    original_quantity BIGINT NOT NULL,
    filled_quantity BIGINT NOT NULL,
    status VARCHAR(32) NOT NULL,
    last_sequence BIGINT NOT NULL,
    UNIQUE (account_id, client_order_id)
);

CREATE TABLE executions_read_model (
    execution_id BIGINT PRIMARY KEY,
    sequence BIGINT NOT NULL UNIQUE,
    buy_order_id BIGINT NOT NULL,
    sell_order_id BIGINT NOT NULL,
    symbol VARCHAR(12) NOT NULL,
    price BIGINT NOT NULL,
    quantity BIGINT NOT NULL
);
