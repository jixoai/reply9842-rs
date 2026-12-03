# syntax=docker/dockerfile:1
#
# Benchmark image for reply9842 / reply9842-rs.
#
# Why a container instead of running on the host: the W4/W5 workloads open
# enough sockets to exhaust the host's ephemeral port range (macOS gives
# 16384 ports and holds closed ones in TIME_WAIT for 30 s). When that happens
# *every* new outbound connection on the machine fails, not just the benchmark's
# — that is how a 10-concurrency run once knocked the owner's AI clients offline.
# Inside a container the port pool, the TIME_WAIT table and the file descriptors
# are all scoped to the container, so a pathological run harms nothing outside.
#
# Linux also gives us /proc/<pid>/io, i.e. real block IO per process. The macOS
# sampler could only report RSS and CPU (see tools/bench/sample.py), so this
# image produces the IO column the benchmark report needs.

FROM rust:1-slim-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
        python3 \
        openssl \
        netcat-openbsd \
        curl \
        ca-certificates \
        procps \
    && rm -rf /var/lib/apt/lists/*

# Go is only needed for the Go reference implementation (`--impl go`). The
# benchmark compares Rust against the Go build, so ship both toolchains.
COPY --from=golang:1.24-bookworm /usr/local/go /usr/local/go
ENV PATH=/usr/local/go/bin:/usr/local/cargo/bin:$PATH

RUN cargo --version && go version && python3 --version

WORKDIR /src

# Default: run the whole workspace test suite. `cargo test` only ever binds
# loopback ports picked by the OS, and everything is scoped to this container.
CMD ["cargo", "test", "--workspace", "--all-features"]
