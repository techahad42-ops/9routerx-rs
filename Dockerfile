FROM rust:1-alpine AS builder
RUN apk add --no-cache build-base
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY catalog ./catalog
RUN cargo build --release --locked

FROM alpine:3.21
RUN apk add --no-cache ca-certificates tzdata \
    && addgroup -S -g 10001 routerx \
    && adduser -S -D -H -u 10001 -G routerx routerx
COPY --from=builder /app/target/release/9routerx-rs /usr/local/bin/9routerx-rs
USER routerx:routerx
ENV ROUTERX_HOST=0.0.0.0 \
    ROUTERX_PORT=20128
EXPOSE 20128
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD wget -qO- http://127.0.0.1:20128/health || exit 1
ENTRYPOINT ["9routerx-rs"]
