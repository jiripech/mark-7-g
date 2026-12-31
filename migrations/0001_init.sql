CREATE TABLE IF NOT EXISTS bank_transactions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    fio_tx_id INTEGER NOT NULL UNIQUE,
    booking_date TEXT NOT NULL,
    amount TEXT NOT NULL,
    currency TEXT NOT NULL DEFAULT 'CZK',
    counterparty_account TEXT,
    counterparty_bank_code TEXT,
    variable_symbol TEXT,
    message TEXT,
    raw_json TEXT NOT NULL,
    fetched_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_bank_transactions_vs
    ON bank_transactions (variable_symbol);

CREATE INDEX IF NOT EXISTS idx_bank_transactions_booking_date
    ON bank_transactions (booking_date);

