# The Trove server: one static program, another one that reaches it from afar, and nothing else.
# Builds for amd64 and arm64 on any machine, because the compiler runs natively and cross-compiles.
FROM --platform=$BUILDPLATFORM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends python3-pip \
 && pip install --break-system-packages --no-cache-dir ziglang==0.15.2 cargo-zigbuild==0.25.1
WORKDIR /src
COPY . .
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) t=x86_64-unknown-linux-musl ;; \
      arm64) t=aarch64-unknown-linux-musl ;; \
      *) echo "There is no image for $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && rustup target add "$t" wasm32-unknown-unknown \
 && cargo zigbuild --release --locked -p trove-server --target "$t" \
 && install -D "target/$t/release/trove-server" /out/trove-server

FROM --platform=$BUILDPLATFORM golang:1.27-alpine AS away
WORKDIR /src
COPY away/go.mod away/go.sum ./
RUN go mod download
COPY away .
ARG TARGETARCH
RUN CGO_ENABLED=0 GOARCH=$TARGETARCH go build -trimpath -ldflags '-s -w' -o /out/trove-away .

FROM scratch
COPY LICENSE THIRD-PARTY-LICENSES.txt /
COPY --from=build /out/trove-server /trove-server
COPY --from=away /out/trove-away /trove-away
LABEL org.opencontainers.image.title="Trove" \
      org.opencontainers.image.description="Keeps folders of ordinary files in step between computers" \
      org.opencontainers.image.source="https://github.com/Tangentabacus/Trove" \
      org.opencontainers.image.licenses="Apache-2.0 AND LicenseRef-Commons-Clause"
ENV TROVE_DATA=/data
VOLUME /data
EXPOSE 8443
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=60s --timeout=10s --start-period=30s CMD ["/trove-server", "healthcheck"]
ENTRYPOINT ["/trove-server"]
