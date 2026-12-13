# Build WhaleRein Access as a small static Go binary using native cross-compilation.
FROM --platform=$BUILDPLATFORM golang:1.27.5-alpine3.24@sha256:b06f2e2c1335c73a9a528db388690cf5190e2d93d1352bfe962ddd2cfc21b968 AS build
WORKDIR /src
COPY go.mod go.sum ./
RUN go mod download
COPY services/access ./services/access
COPY proto ./proto
ARG TARGETOS TARGETARCH
RUN CGO_ENABLED=0 GOOS=$TARGETOS GOARCH=$TARGETARCH go build \
    -trimpath -ldflags="-s -w" \
    -o /out/whalerein-access ./services/access/cmd/server && \
    CGO_ENABLED=0 GOOS=$TARGETOS GOARCH=$TARGETARCH go build \
    -trimpath -ldflags="-s -w" \
    -o /out/whalerein-access-backup ./services/access/cmd/backup

# The runtime needs no package installation: CA trust comes from the build
# stage and BusyBox provides the healthcheck wget applet.
FROM alpine:3.24.4@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
RUN addgroup -S whalerein && adduser -S -G whalerein whalerein && \
    mkdir -p /var/lib/whalerein/payloads /var/lib/whalerein/data && \
    chown -R whalerein:whalerein /var/lib/whalerein
COPY --from=build /out/whalerein-access /usr/local/bin/whalerein-access
COPY --from=build /out/whalerein-access-backup /usr/local/bin/whalerein-access-backup
USER whalerein
EXPOSE 8080 8081
ENTRYPOINT ["whalerein-access"]
CMD ["--config", "/etc/whalerein/access.yaml"]
