# The base image carries the (slow-changing) apt dependencies and is built
# from Dockerfile.base. Keeping it separate means a --no-cache rebuild here
# (to pull the latest pi) does not re-fetch all the apt packages.
ARG BASE_IMAGE=orka-base:latest
FROM ${BASE_IMAGE}

ARG USER_UID=1000
ARG USER_GID=1000
ARG UNAME=appuser
# Host $HOME, so bind mounts at host-home paths (~/.pi, ~/.agents) land in
# the container home.  macOS homes live under /Users.
ARG USER_HOME=/home/${UNAME}
ARG VERSION=latest

# Create a group and user matching the host's uid/gid so volume-mounted paths
# have the correct ownership inside the container.
RUN set -e; \
    mkdir -p "$(dirname "$USER_HOME")"; \
    getent group  "$USER_GID" >/dev/null 2>&1 || groupadd  -g "$USER_GID" "$UNAME"; \
    getent passwd "$USER_UID" >/dev/null 2>&1 || useradd -m -d "$USER_HOME" -u "$USER_UID" -g "$USER_GID" -s /bin/bash "$UNAME"; \
    mkdir -p "$USER_HOME"

RUN chown -R "$USER_UID:$USER_GID" "$USER_HOME"

# Isolated install root for pi and its bun globals.  Lives outside $HOME so
# that mounted presets (e.g. bun, uv) can never shadow it.
# The Chrome binary from the base image lives in /opt/browser-cache and is only
# read at runtime, so it needs no ownership change.
RUN mkdir -p /opt/pi-bun \
    && chown -R "$USER_UID:$USER_GID" /opt/pi-bun

WORKDIR "$USER_HOME"

# Switch to the non-root user
USER $UNAME

# Ensure HOME is correct for our user (base image sets it for the bun user)
ENV HOME="$USER_HOME"

# Point bun's global install to the isolated pi directory so it is never
# reachable from a user-mounted ~/.bun or a preset-injected PATH.
ENV BUN_INSTALL="/opt/pi-bun"
ENV BUN_INSTALL_BIN="/opt/pi-bun/bin"
ENV PATH="/opt/pi-bun/bin:$PATH"

# Install pi before copying entrypoint.sh so that changes to the
# entrypoint script don't bust the expensive bun install cache layer.
RUN bun install --global @earendil-works/pi-coding-agent@${VERSION} && \
    which pi

# Extensions under the bind-mounted ~/.pi/agent/extensions import
# @earendil-works/* and typebox as peer dependencies.  Bun resolves those by
# walking node_modules upwards from the extension file; finding none, its
# auto-install fetches pi's whole dependency tree from the registry (~180 MB)
# on every start, and --rm throws it away again.  $HOME is an ancestor of the
# mount and cannot be shadowed by it, so a node_modules symlink here points
# that walk at the global install instead.
RUN test -d "$BUN_INSTALL/install/global/node_modules/@earendil-works/pi-coding-agent" && \
    ln -s "$BUN_INSTALL/install/global/node_modules" "$USER_HOME/node_modules"

COPY ./entrypoint.sh /usr/local/bin/entrypoint.sh
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
