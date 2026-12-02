# syntax=docker/dockerfile:1.7
# Oxibill — image de production multi-étapes.
#   docker build -t oxibill .
#   docker run --env-file .env -p 8080:8080 oxibill

# ---------- Étape 1 : compilation ----------
FROM rust:1-bookworm AS builder
WORKDIR /build

# Cache des dépendances : on compile d'abord un binaire factice avec Cargo.toml / Cargo.lock
# (couche réutilisée tant que ces deux fichiers ne changent pas ; --locked refuse un Cargo.lock périmé).
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/deps/oxibill* target/release/oxibill*

# Sources réelles (les migrations sont embarquées dans le binaire par sqlx::migrate!).
COPY src ./src
COPY migrations ./migrations
# touch : les fichiers copiés gardent une date plus ancienne que le binaire factice compilé
# ci-dessus ; sans ça, cargo peut juger le programme « à jour » et livrer le main() vide.
RUN touch src/main.rs \
    && cargo build --release --locked \
    && strip target/release/oxibill \
    && test "$(stat -c %s target/release/oxibill)" -gt 2000000 \
    && echo "Binaire Oxibill : $(stat -c %s target/release/oxibill) octets"

# ---------- Étape 2 : exécution ----------
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends ca-certificates curl tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 oxibill \
    && useradd --system --uid 10001 --gid oxibill --home-dir /app --shell /usr/sbin/nologin oxibill

WORKDIR /app
COPY --from=builder /build/target/release/oxibill /usr/local/bin/oxibill
COPY templates ./templates
COPY static ./static
COPY themes ./themes
COPY migrations ./migrations
# Le code et les templates restent à root (lecture seule pour l'application) ; seuls les dossiers
# écrits par Oxibill lui appartiennent. Un volume nommé neuf hérite de ces droits à sa création.
RUN mkdir -p /app/uploads /app/themes/_overrides \
    && chown oxibill:oxibill /app/uploads /app/themes/_overrides

ENV BIND=0.0.0.0:8080 \
    TEMPLATES_DIR=/app/templates \
    THEMES_DIR=/app/themes \
    STATIC_DIR=/app/static \
    UPLOADS_DIR=/app/uploads \
    RUST_LOG=oxibill=info,tower_http=warn,sqlx=warn

USER 10001:10001
EXPOSE 8080
VOLUME ["/app/uploads", "/app/themes/_overrides"]

# --start-interval (Docker 25+, ignoré avant) : vérifie toutes les 2 s pendant le démarrage,
# l'installateur voit donc l'état « healthy » en quelques secondes au lieu de 30.
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --start-interval=2s --retries=3 \
    CMD ["curl", "-fsS", "-o", "/dev/null", "--max-time", "4", "http://127.0.0.1:8080/health"]

ENTRYPOINT ["/usr/local/bin/oxibill"]
