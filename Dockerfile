# syntax=docker/dockerfile:1

# Flock in a container.
#
#   docker build -t flock .                  # with a software GPU (Mesa lavapipe) for pod[gpu]
#   docker build -t flock:slim --target slim .   # without it (smaller; pod[gpu] has no GPU)
#
#   docker run --rm flock run /usr/share/flock/examples/phase7/dice.flk
#   docker run --rm -v "$PWD:/work" flock run main.flk
#   docker run --rm -it flock repl

# ---- build ----
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY std std
# Cargo.toml names this test, so cargo wants the file to be there.
COPY tests/game_window.rs tests/
# Without sound: a container has no speakers, and sound needs ALSA to build.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --no-default-features --features game \
 && cp target/release/flock /usr/local/bin/flock

# ---- runtime, without a GPU driver ----
FROM debian:bookworm-slim AS slim
# tini: Ctrl+C and `docker stop` reach flock, and finished isolated pods are reaped.
# libvulkan1: the Vulkan loader, so pod[gpu] can use a GPU passed in from the host.
RUN apt-get update \
 && apt-get install -y --no-install-recommends tini libvulkan1 \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/flock /usr/local/bin/flock
COPY examples /usr/share/flock/examples
RUN useradd --create-home --uid 1000 flock
USER flock
WORKDIR /work
ENTRYPOINT ["/usr/bin/tini", "--", "flock"]
CMD ["help"]

# ---- runtime with a software GPU (the default) ----
FROM slim AS full
USER root
# Mesa's lavapipe: a Vulkan driver that runs on the CPU, so pod[gpu] works anywhere.
RUN apt-get update \
 && apt-get install -y --no-install-recommends mesa-vulkan-drivers \
 && rm -rf /var/lib/apt/lists/* \
 && install -d -m 0700 -o flock -g flock /tmp/runtime-flock
# Mesa complains on every GPU call when this isn't set.
ENV XDG_RUNTIME_DIR=/tmp/runtime-flock
USER flock
