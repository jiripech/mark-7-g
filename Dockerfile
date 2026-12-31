FROM rust:1.100-slim-trixie AS builder

WORKDIR /app

# Install build dependencies required by crates (e.g., rustls/sqlite/openssl if needed)
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        pkg-config \
        libssl-dev \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Copy manifests first to leverage Docker layer caching
COPY Cargo.toml Cargo.lock* ./

# Create a dummy main.rs to pre-compile dependencies
RUN mkdir -p src \
    && echo "fn main() {}" > src/main.rs \
    && cargo build --release \
    && rm -rf src

# Copy actual source code and migrations
COPY src ./src
# Copy actual migrations
COPY migrations ./migrations

# Build the release binary (touch main.rs so Cargo rebuilds app code)
RUN touch src/main.rs \
    && cargo build --release --locked

# ---------------------------------------------------------------------------

FROM debian:trixie-slim AS runtime

ENV APP_ENV=production \
    BIND_ADDR=0.0.0.0:8000 \
    DATABASE_URL=sqlite:///data/mark7g.db?mode=rwc \
    DATA_DIR=/data \
    TZ=Europe/Prague

WORKDIR /app

# Install runtime dependencies: TLS certs, pdftotext (poppler-utils), and Tesseract OCR (Czech)
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        tzdata \
        poppler-utils \
        tesseract-ocr \
        tesseract-ocr-ces \
    && rm -rf /var/lib/apt/lists/*

# Create a non-root user and persistent data directory
RUN useradd --system --uid 10001 --create-home mark7g \
    && mkdir -p /data/invoices \
    && chown -R mark7g:mark7g /app /data

COPY --from=builder --chown=mark7g:mark7g /app/target/release/mark-7-g /usr/local/bin/mark-7-g

USER mark7g
EXPOSE 8000

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["sh", "-c", "curl -fsS http://127.0.0.1:8000/health >/dev/null || exit 1"]

CMD ["/usr/local/bin/mark-7-g"]
