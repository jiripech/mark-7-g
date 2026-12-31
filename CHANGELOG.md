# Changelog

All notable changes to `mark-7-g` will be documented in this file.
Use 0.1.0 section as template for new sections.

## [0.1.3] - 2026-12-31

- **Added** Accounting MVP data model migration (`chart_of_accounts`,
  `source_documents`, `journal_entries`, `journal_lines`).
- **Added** JSON upload and accounting APIs for multi-file receipt/invoice
  ingestion, chart-of-accounts management, draft journal review, and sign-off.
- **Added** Reusable upload ingestion path that stores files, computes SHA-256,
  infers issue/booking dates, and auto-classifies documents into accounting
  categories.
- **Added** Seeded default chart-of-accounts records for overhead costs,
  advance settlement, direct production costs, various assets, and supplier
  payables.
- **Added** OpenAPI specification in `docs/openapi.yaml` for the current
  health, accounts, upload, and journal API endpoints and payload schemas.
- **Changed** Documentation writer agent responsibilities/permissions now
  explicitly include maintaining `docs/openapi.yaml`.
- **Changed** Coordinator and reviewer agent instructions now enforce an
  explicit pre-completion check that user-visible changes are reflected in
  `CHANGELOG.md`.
- **Added** Focused API tests for accounting endpoints (seeded accounts listing
  and sign-off rejection for unbalanced journal entries).

## [0.1.2] - 2026-12-31

- **Added** .markdowndlintignore
- **Added** `mark-7-g-coordinator` agent for TDD planning and
  cross-agent implementation coordination.
- **Added** `mark-7-g-auditor` agent for final code, markdown/documentation,
  and workflow issue detection before task completion.
- **Changed** Docker publishing is triggered only by version tags instead
  of pushes to `master`.
- **Added** Non-blocking startup availability checks for configured IMAP and
  SMTP servers, with result logging. IMAP checks require implicit TLS on port
  993 and do not attempt plaintext credential login; credentials containing
  CR, LF, or NUL characters are rejected.

## [0.1.1] - 2026-12-31

- **Added** Docker build and push workflow with documentation for
  Docker Hub publishing
- **Fixed** Docker health checks now use `curl` to verify `/health`.
- **Fixed** Docker Compose starts without a `.env` file.
- **Fixed** Fio polling preserves configured positive intervals in seconds and
  uses a one-second interval for `0`.

## [0.1.0] - 2026-12-14

- **Fixed**
  - `dead_code` warning: field `db` in `AppState` struct never
  read — added `#[allow(dead_code)]` attribute.
  - `dead_code` warnings: fields `account_number`, `bank_code`,
  and `message` in `FioTransaction` struct never read — added
  `#[allow(dead_code)]` attributes.

- **Added** Initial codebase setup with SQLite, Fio API integration,
  Tokio runtime, Axum web server, and cron-based transaction sync.
- **Added** [.env.example "Example settings"](.env.example)
