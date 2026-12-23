# Reproducible dev/bench image for rusty-sqlite.
#
#   docker compose build
#   docker compose run --rm rusty bash
#
# The image deliberately has no project-specific layers: the repository is
# bind-mounted at /work by docker-compose.yml, so rebuilds are only needed when
# the toolchain or system packages change.

FROM rust:1-slim-bookworm

# Match the host user so files written through the bind mount stay owned by
# the invoking user. The wrapper scripts pass these in from `id -u`/`id -g`.
ARG UID=1000
ARG GID=1000
ARG USERNAME=rusty

# The slim image has no compiler drops; add only what the SQLite oracle and
# scripts/fetch-sqlite.sh need (curl + unzip).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        bash \
        ca-certificates \
        curl \
        git \
        sqlite3 \
        unzip \
    && rm -rf /var/lib/apt/lists/*

# The stable toolchain is already in the image; only add the components
# rust-toolchain.toml asks for, then drop rustup's download cache.
RUN rustup component add rustfmt clippy \
    && rustc --version \
    && cargo --version \
    && rm -rf /usr/local/rustup/downloads /usr/local/rustup/tmp

# rust-toolchain.toml selects the "stable" channel, but the rust base image
# installs a pinned version under its version name. Alias "stable" to it with a
# symlink (no extra bytes) so rustup does not re-download the whole toolchain
# every time a container starts.
RUN set -eux; \
    host="$(rustc -vV | sed -n 's/^host: //p')"; \
    active="$(rustup show active-toolchain | cut -d' ' -f1)"; \
    if [ ! -e "/usr/local/rustup/toolchains/stable-$host" ]; then \
        ln -s "$active" "/usr/local/rustup/toolchains/stable-$host"; \
    fi

# Create the matching user, and make the cache mount points writable by it.
# Only CARGO_HOME needs to be writable at run time (registry/git are mounted
# volumes). Recursively chowning RUSTUP_HOME would copy the whole toolchain into
# this layer and double its size, so leave the toolchain read-only.
RUN set -eux; \
    if ! getent group "$GID" >/dev/null; then \
        groupadd --gid "$GID" "$USERNAME"; \
    fi; \
    if ! getent passwd "$UID" >/dev/null; then \
        useradd --uid "$UID" --gid "$GID" --create-home --shell /bin/bash "$USERNAME"; \
    fi; \
    mkdir -p "/home/$USERNAME" /usr/local/cargo/registry /usr/local/cargo/git /work/target; \
    chown -R "$UID:$GID" "/home/$USERNAME" /work/target; \
    chown "$UID:$GID" /usr/local/cargo /usr/local/cargo/registry /usr/local/cargo/git

ENV HOME=/home/rusty \
    CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_TERM_COLOR=always \
    PATH=/usr/local/cargo/bin:$PATH

WORKDIR /work
USER ${UID}:${GID}

CMD ["bash"]
