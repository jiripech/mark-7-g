# Mark 7-G

> *"I'm sorry, Hermes, I have to let you go. You're the lowest-rated employee."*
> — Bureaucracy Central

**Mark 7-G** is a self-hosted, Dockerized accounting automation and
reconciliation service written in **Rust** for small Czech limited liability
companies (*s.r.o.*) with employees and VAT registration (*plátce DPH*).

Instead of locking your company into a single proprietary accounting suite
or relying on one person's manual spreadsheets, Mark 7-G runs as a background
service and web portal. It fetches bank movements via the Fio Bank API, pulls
incoming invoices over IMAP, extracts invoice data and verifies payment status,
watches for missing recurring payments, generates `.kpc` (ABO) payment batch
files for manual bank import, and gives any external accountant a clear web
view to inspect records and advise on edge cases.

---

## Core Capabilities

### Phase 1: Bank Sync, Invoice Ingestion & Payment Verification

- **Fio Bank API Integration:** Periodically fetches account movements via the
Fio API and stores archival `.gpc` (ABO) statements alongside structured
transaction records with cryptographic deduplication (`SHA-256`).
- **IMAP Invoice Collector:** Polls a dedicated invoice mailbox for attachments
(PDF, ISDOC/XML, scanned images) and saves immutable original files.
- **Hybrid Extraction Pipeline:**
  1. **ISDOC / XML** parsing (100% structured accuracy where available).
  2. **PDF text extraction** (`pdftotext`) for digitally generated invoices.
  3. **OCR fallback** (`tesseract` with Czech language pack) for scanned
    documents and images.
- **Payment Matching & Status Tracking:** Matches incoming invoices against
  outgoing Fio bank transactions (by variable symbol, amount, currency, and
  counterparty account) so you can see what is paid, unpaid, partial,
  or overdue.
- **Accountant Web View:** Browser-based interface allowing any accountant to
  review invoices, check VAT tax points (*DUZP*), inspect payment matches,
  and export bundles without needing local access to a single operator's
  machine.

### Phase 2: Recurring Watchdog, `.kpc` Batches & Payroll/Attendance Prep

- **Recurring Payment Watchdog:** Tracks expected recurring obligations (rent,
  utilities, tax/insurance advances, regular suppliers) and alerts when
  an expected invoice or payment has not occurred.
- **ABO (`.kpc`) Payment Batch Generator:** Builds `.kpc` payment order files
  for approved payables/recurring items and sends them to an authorized person
  to review and import into Fio Internetbanking.
- **Attendance & Payroll Support:** Collects employee attendance/hours and
  prepares monthly summaries to support payroll processing and statutory
  reporting.

---

## High-Level Architecture

```text
┌──────────────┐      ┌───────────────┐      ┌──────────────────┐
│ IMAP Mailbox │      │ Fio Bank API  │      │ Attendance / UI  │
└──────┬───────┘      └───────┬───────┘      └────────┬─────────┘
       │                      │                       │
       ▼                      ▼                       ▼
┌─────────────────────────────────────────────────────────────────┐
│                    Mark 7-G (Rust + Docker)                     │
│  ┌─────────────┐  ┌──────────────────┐  ┌─────────────────────┐   │
│  │ IMAP Poller │  │ ISDOC/PDF/OCR    │  │ Fio Sync & Matcher  │   │
│  └──────┬──────┘  └────────┬─────────┘  └──────────┬──────────┘   │
│         └──────────────────┼──────────────────────┘             │
│                            ▼                                    │
│              ┌────────────────────────────┐                     │
│              │ Database + Immutable Store │                     │
│              └─────────────┬──────────────┘                     │
│                            │                                    │
│              ┌─────────────▼──────────────┐                     │
│              │ Accountant Web Portal      │                     │
│              └────────────────────────────┘                     │
└─────────────────────────────────────────────────────────────────┘
```

## Compliance Notes

Czech accounting law does not mandate a specific commercial accounting program,
provided records remain verifiable, unaltered, and readable for statutory
retention periods.

Store original files and .gpc exports immutably with SHA-256 checksums, and log
manual edits or accountant overrides with timestamps and actor info.

Keep payment execution under human control: .kpc files are generated for review
and import into Fio Internetbanking rather than automating bank transfers
blindly.

## Docker

The Compose configuration can be started directly from a fresh checkout.
Copy `.env.example` to `.env` to configure optional integrations; the `.env`
file is not required for the service to start.

`FIO_POLL_INTERVAL_SECONDS` is a duration in seconds. Positive values are
scheduled at their exact configured precision (for example, `90` runs every
90 seconds); `0` is treated as one second.

### Docker Hub publishing

The Docker build workflow uses the GitHub **production** Environment for
pushes. Configure these Environment secrets in that Environment:

- `DOCKER_NAMESPACE` — Docker Hub namespace or organization
- `DOCKER_USERNAME` — Docker Hub username
- `DOCKER_TOKEN` — Docker Hub access token
- `DOCKER_IMAGE` — Docker Hub image name

Pull requests only build. Pushes for `v*` tags publish the version tag,
`latest`, and `sha-<short SHA>`.

After the web listener starts, Mark 7-G performs non-blocking availability
checks for configured IMAP and SMTP servers. The IMAP check requires implicit
TLS on port 993 and uses `LOGIN` followed by `LOGOUT`; it does not attempt
plaintext credential login. IMAP usernames and passwords containing CR, LF, or
NUL characters are rejected. SMTP uses `EHLO` followed by `QUIT`. Success and
failure results, including connection errors, are written to the application
log. Mail check failures do not prevent the web service from starting.

## Accounting upload API (MVP)

Mark 7-G now exposes JSON APIs for invoice/receipt ingestion from external web
frontends (including static frontends hosted on GitHub Pages):

- `POST /api/documents/upload` (multipart): accepts multiple files, stores them
  under `DATA_DIR/uploads`, computes SHA-256, classifies each document into
  accounting categories, creates draft journal entries and draft journal lines.
- `GET /api/journal/entries`: lists draft and signed-off journal entries.
- `PUT /api/journal/entries/:entry_id/lines`: replaces draft lines so an
  accountant can correct/edit draft booking.
- `POST /api/journal/entries/:entry_id/signoff`: validates balancing and marks
  the journal entry as signed off.
- `GET /api/accounts` and `POST /api/accounts`: list and update the chart of
  accounts used by auto-booking.
- `DELETE /api/accounts/:code`: deactivate an account (protected if used by
  signed-off journal entries).
- `GET /api/journal/entries/:entry_id`: retrieve a journal entry including all
  lines for review/edit workflows.

Current date assignment for uploaded documents follows:

1. extracted date when detected in text,
2. date parsed from filename,
3. upload date (Europe/Prague).

In this MVP, text extraction is available for text/XML/JSON uploads. PDF/image
OCR parsing remains part of the next extraction phase.

## Development Agents

Repository custom agents for VS Code Copilot are defined in
`.github/agents/`:

- `mark-7-g-coordinator` analyzes a task, creates a TDD implementation
  plan, coordinates specialists, and completes final verification.
- `mark-7-g-tester` adds focused regression coverage and runs relevant tests.
- `mark-7-g-fixer` implements confirmed fixes and narrowly scoped features.
- `mark-7-g-documentation-writer` maintains README and changelog content.
- `mark-7-g-reviewer` reviews completed diffs for bugs and requirement violations.
- `mark-7-g-auditor` performs final cross-surface audits for code, markdown/docs,
  and workflow issues before completion is reported.

## API

[OpenAPI documentation][swaggerDocumentationUrl] is maintained
  by mark-7-g-documentation-writer

[swaggerDocumentationUrl]: https://editor.swagger.io/?url=https://raw.githubusercontent.com/jiripech/mark-7-g/refs/heads/master/docs/openapi.yaml
