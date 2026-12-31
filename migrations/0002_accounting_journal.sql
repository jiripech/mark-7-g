CREATE TABLE IF NOT EXISTS chart_of_accounts (
    code TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    category TEXT NOT NULL,
    is_active INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    CHECK(category IN ('overhead_costs', 'advance_settlement', 'direct_production_costs', 'various_assets')),
    CHECK(is_active IN (0, 1))
);

CREATE TABLE IF NOT EXISTS source_documents (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source TEXT NOT NULL,
    original_filename TEXT NOT NULL,
    stored_path TEXT NOT NULL,
    mime_type TEXT,
    sha256 TEXT NOT NULL UNIQUE,
    file_size_bytes INTEGER NOT NULL,
    issue_date TEXT,
    booking_date TEXT NOT NULL,
    amount_minor INTEGER,
    currency TEXT NOT NULL DEFAULT 'CZK',
    category TEXT NOT NULL,
    analysis_json TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    CHECK(category IN ('overhead_costs', 'advance_settlement', 'direct_production_costs', 'various_assets'))
);

CREATE INDEX IF NOT EXISTS idx_source_documents_booking_date
    ON source_documents (booking_date);

CREATE TABLE IF NOT EXISTS journal_entries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    document_id INTEGER NOT NULL,
    entry_date TEXT NOT NULL,
    description TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'draft',
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    signed_off_at TEXT,
    CHECK(status IN ('draft', 'signed_off')),
    FOREIGN KEY(document_id) REFERENCES source_documents(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_journal_entries_status
    ON journal_entries (status);

CREATE TABLE IF NOT EXISTS journal_lines (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    entry_id INTEGER NOT NULL,
    account_code TEXT NOT NULL,
    side TEXT NOT NULL,
    amount_minor INTEGER NOT NULL,
    currency TEXT NOT NULL DEFAULT 'CZK',
    line_description TEXT NOT NULL,
    CHECK(side IN ('debit', 'credit')),
    CHECK(amount_minor >= 0),
    CHECK(length(currency) = 3),
    FOREIGN KEY(entry_id) REFERENCES journal_entries(id) ON DELETE CASCADE,
    FOREIGN KEY(account_code) REFERENCES chart_of_accounts(code)
);

CREATE INDEX IF NOT EXISTS idx_journal_lines_entry_id
    ON journal_lines (entry_id);
