FROM rust:alpine AS api
RUN apk add --no-cache musl-dev gcc make
WORKDIR /src
COPY --from=wallet-src Cargo.toml Cargo.lock ./
COPY --from=wallet-src src/ src/
COPY --from=wallet-src tests/ tests/
RUN cargo test --locked --all-targets -j 2 && cargo build --locked --release --bin wallet-api -j 2

FROM alpine:3.22
ARG BUILD_REVISION=unknown
RUN apk add --no-cache ca-certificates \
    && addgroup -g 10001 -S appgroup \
    && adduser -u 10001 -S -G appgroup appuser
WORKDIR /app
COPY --from=api /src/target/release/wallet-api /app/wallet-api
COPY --from=api /src/Cargo.lock /app/Cargo.lock
USER 10001:10001
EXPOSE 5000
ENV APP_BUILD_REVISION=${BUILD_REVISION} WALLET_TRACKER_REQUIRE_MANAGED_KEYS=true WALLET_TRACKER_STDOUT_LOG=true
CMD ["/app/wallet-api"]
