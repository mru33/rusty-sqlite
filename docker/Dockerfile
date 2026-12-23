# Reproducible dev/bench image for rusty-sqlite.
#
#   docker compose build
#   docker compose run --rm rusty bash
#
# The image deliberately has no project-specific layers: the repository is
# bind-mounted at /work by docker-compose.yml, so rebuilds are only needed when
# the toolchain or system packages change.

FROM rust:1-bookworm

# Match the host user so files written through the bind mount stay owned by
# the invoking user. The wrapper scripts pass these in from `id -u`/`id -g`.
ARG UID=1000
ARG GID=1000
ARG USERNAME=rusty

# bash + the toolchain are already in the Rust image; these add the SQLite
# oracle and everything scripts/fetch-sqlite.sh needs (curl + unzip).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        bash \
        ca-certificates \
        curl \
        git \
        sqlite3 \
        unzip \
    && rm -rf /var/lib/apt/lists/*

# Install the stable toolchain (and the components rust-toolchain.toml asks
# for) at build time so the container never needs rustup network access.
RUN rustup toolchain install stable --profile minimal --component rustfmt --component clippy \
    && rustup default stable \
    && rustc --version \
    && cargo --version

# Create the matching user, and make the toolchain and cache mount points
# writable by it.
RUN set -eux; \
    if ! getent group "$GID" >/dev/null; then \
        groupadd --gid "$GID" "$USERNAME"; \
    fi; \
    if ! getent passwd "$UID" >/dev/null; then \
        useradd --uid "$UID" --gid "$GID" --create-home --shell /bin/bash "$USERNAME"; \
    fi; \
    mkdir -p "/home/$USERNAME" /usr/local/cargo/registry /usr/local/cargo/git; \
    chown -R "$UID:$GID" "/home/$USERNAME" /usr/local/cargo /usr/local/rustup

ENV HOME=/home/rusty \
    CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_TERM_COLOR=always \
    PATH=/usr/local/cargo/bin:$PATH

WORKDIR /work
USER ${UID}:${GID}

CMD ["bash"]
