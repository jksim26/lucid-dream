# lucid-dream on a server, with no home computer: see README.md beside this.
FROM debian:trixie-slim

# Claude Code comes from Anthropic's own signed apt repository; it runs the
# nightly dream. The key is checked against the fingerprint Anthropic lists at
# https://code.claude.com/docs/en/setup
ARG CLAUDE_FINGERPRINT=31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE
RUN set -eu; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl git gnupg tzdata; \
    curl -fsSL https://downloads.claude.ai/keys/claude-code.asc \
        -o /etc/apt/keyrings/claude-code.asc; \
    gpg --show-keys --with-colons /etc/apt/keyrings/claude-code.asc | grep -q "^fpr:.*:$CLAUDE_FINGERPRINT:"; \
    echo "deb [signed-by=/etc/apt/keyrings/claude-code.asc] https://downloads.claude.ai/claude-code/apt/stable stable main" \
        > /etc/apt/sources.list.d/claude-code.list; \
    apt-get update; \
    apt-get install -y --no-install-recommends claude-code; \
    apt-get purge -y --auto-remove gnupg; \
    rm -rf /var/lib/apt/lists/* /root/.gnupg

# The release for this machine, checked against the release's own checksums.
# A file named lucid-dream-linux-<arch> beside this one is used instead.
ARG LUCID_VERSION=latest
COPY Dockerfile lucid-dream-linux-* /tmp/build/
RUN set -eu; \
    case "$(dpkg --print-architecture)" in amd64) arch=x64 ;; arm64) arch=arm64 ;; \
        *) echo "no lucid-dream release for this processor" >&2; exit 1 ;; esac; \
    file="lucid-dream-linux-$arch"; cd /tmp/build; \
    if [ ! -f "$file" ]; then \
        releases=https://github.com/jksim26/lucid-dream/releases; \
        case "$LUCID_VERSION" in latest) from="$releases/latest/download" ;; \
            *) from="$releases/download/$LUCID_VERSION" ;; esac; \
        curl -fsSLO "$from/$file"; curl -fsSLO "$from/SHA256SUMS"; \
        grep " $file\$" SHA256SUMS | sha256sum -c -; \
    fi; \
    install -m 755 "$file" /usr/local/bin/lucid-dream; \
    cd /; rm -rf /tmp/build; lucid-dream --version

RUN useradd --uid 10001 --create-home lucid \
    && mkdir -p /memory /config && chown lucid:lucid /memory /config \
    && git config --system user.name lucid-dream \
    && git config --system user.email lucid-dream@localhost \
    && git config --system --add safe.directory /memory
COPY start.sh /usr/local/bin/start-lucid-dream

USER lucid
# LUCID_ROOT lets `lucid-dream <command>` in the container find the memory;
# the agent's own sign-in is kept in /config, apart from the memory.
ENV LUCID_ROOT=/memory CLAUDE_CONFIG_DIR=/config/claude DISABLE_AUTOUPDATER=1
VOLUME ["/memory", "/config"]
EXPOSE 7878
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s \
    CMD curl -fsS "http://127.0.0.1:${PORT:-7878}/health" || exit 1
CMD ["sh", "/usr/local/bin/start-lucid-dream"]
