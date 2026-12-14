FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY static static
RUN cargo build --release --locked

# Ubuntu 24.04 ships FFmpeg 6.1, the version this app was tested with.
FROM ubuntu:24.04
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/mediaforge /usr/local/bin/mediaforge
USER 1000
# APP_PASSWORD must be set in the host's settings; the server will not start without it.
ENV BIND=0.0.0.0 ALLOW_ANY_HOST=1 PORT=7860
EXPOSE 7860
CMD ["mediaforge"]
