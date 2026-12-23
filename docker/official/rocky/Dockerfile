# The Wyrd application image on Rocky Linux (amd64 only): single wyrd-server
# executable with compiled Vite SPA assets embedded at build time. It copies
# the Linux bundle `scripts/build.sh` stages in release/ and compiles nothing.
# The bundle must be built on Rocky Linux 9, whose glibc it then links:
#
#   scripts/build.sh image rocky wyrd:rocky
#
# Public ports: HTTP (API, auth, MCP, and embedded SPA) on 8080 and gRPC on
# 50051. No bundled reverse proxy or Node runtime is included.

FROM rockylinux:9-minimal
RUN microdnf install -y --setopt=install_weak_deps=0 \
    ca-certificates tzdata libatomic libstdc++ shadow-utils \
  && microdnf clean all \
  && groupadd -r wyrd && useradd -r -g wyrd -d /app wyrd

COPY release/wyrd-server /usr/local/bin/wyrd-server
COPY docker/official/extras/entrypoint.sh /entrypoint.sh
RUN chmod 0755 /usr/local/bin/wyrd-server /entrypoint.sh \
  && /usr/local/bin/wyrd-server --version \
  && /usr/local/bin/wyrd-server check-spa \
  && mkdir -p /app /var/lib/wyrd/storage /var/lib/wyrd/bifrost \
  && chown -R wyrd:wyrd /app /var/lib/wyrd

# Mount /var/lib/wyrd persistently: local artifact storage and Scribe's
# private WAL/staging live there. Postgres and the signing key are external.
ENV WYRD_SERVER_BIND=0.0.0.0:8080 \
    WYRD_GRPC_BIND=0.0.0.0:50051 \
    WYRD_STORAGE_URL=file:///var/lib/wyrd/storage \
    WYRD_BIFROST_DATA_DIR=/var/lib/wyrd/bifrost
VOLUME ["/var/lib/wyrd"]
WORKDIR /app
USER wyrd
EXPOSE 8080 50051
CMD ["/entrypoint.sh"]
