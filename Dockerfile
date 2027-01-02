# The single-node server image (#125): docs/docker.md says how to run it.
# Two static binaries, a tiny init and a config file on an empty base. There
# is no shell or package manager inside.

# The toolchain CI tests the engine with. Alpine's Rust links musl
# statically, so the binaries run with nothing else in the image.
FROM rust:1.89.0-alpine3.22@sha256:4b800f2e72e04be908e5f634c504c741bd943b763d1d8ad7b096cc340e1b5b46 AS build
RUN apk add --no-cache musl-dev tini-static
WORKDIR /src
COPY . .
RUN CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked \
    --bin youdahedb-server --bin youdahedb-cli
RUN mkdir -p /data /out/bin /out/etc/youdahedb /out/licenses \
 && cp target/release/youdahedb-server target/release/youdahedb-cli /sbin/tini-static /out/bin/ \
 && cp docker/server.toml /out/etc/youdahedb/server.toml \
 && cp LICENSE /out/licenses/youdahedb && cp docker/tini-LICENSE /out/licenses/tini

FROM scratch
LABEL org.opencontainers.image.source="https://github.com/Youdahe123/youdaheDB" \
      org.opencontainers.image.description="youdaheDB, one node" \
      org.opencontainers.image.licenses="MIT"
COPY --from=build /out/ /
# a new volume takes this empty folder's owner, so the server can write to it
COPY --from=build --chown=65532:65532 /data /data
ENV PATH=/bin
USER 65532:65532
VOLUME /data
EXPOSE 7878
# The kernel ignores SIGTERM sent to a container's first process unless the
# process handles it, and the server doesn't. tini does: it passes the signal
# on, so `docker stop` ends the server at once (exit 143), not after 10 s.
# --users-file is a flag as well as a setting, so a config file mounted over
# ours that leaves users_file out can't start a server with no logins.
ENTRYPOINT ["/bin/tini-static", "--", "/bin/youdahedb-server", \
            "--config", "/etc/youdahedb/server.toml", "--users-file", "/data/users"]
