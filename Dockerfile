# Build
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked

# Run
FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --create-home --home-dir /var/lib/h3x h3x
COPY --from=build /src/target/release/h3x /usr/local/bin/h3x
USER h3x
# Config, certificate and database all live here; mount a volume on it.
WORKDIR /var/lib/h3x
VOLUME /var/lib/h3x
# QUIC runs over UDP.
EXPOSE 5000/udp
ENTRYPOINT ["h3x"]
CMD ["server"]
