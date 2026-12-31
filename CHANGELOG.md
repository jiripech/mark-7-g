# Changelog

All notable changes to `mark-7-g` will be documented in this file.
Use 0.1.0 section as template for new sections.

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
