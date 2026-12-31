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

Pull requests only build. Pushes to `master` publish `latest` and a
`sha-<short SHA>` tag; pushes for `v*` tags publish the version tag, `latest`,
and `sha-<short SHA>`.
