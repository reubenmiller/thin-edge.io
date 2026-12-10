# Runs tests/broker-bench against tedge-broker, nats-server and mosquitto on
# Linux (musl), so the figures are reproducible and comparable across
# machines. Build it with tests/broker-bench/docker.sh, which cross-compiles
# tedge for each platform first:
#
#   tests/broker-bench/docker.sh                       # this machine's platform
#   PLATFORMS="linux/arm64 linux/amd64" tests/broker-bench/docker.sh
#
# The build context is tests/broker-bench, holding a tedge binary per
# platform at bin/tedge-<TARGETARCH> (amd64, arm64).

ARG GO_VERSION=1.26
ARG ALPINE_VERSION=3.22
ARG NATS_SERVER_VERSION=v2.15.3

FROM golang:${GO_VERSION}-alpine${ALPINE_VERSION} AS go
ARG NATS_SERVER_VERSION
ENV CGO_ENABLED=0
WORKDIR /src
COPY go.mod go.sum ./
RUN go mod download
COPY *.go ./
COPY cmd ./cmd
RUN go build -trimpath -o /out/brokerbench . && go build -trimpath -o /out/powercut ./cmd/powercut
# The reference broker, built from its tagged module (checked against the Go checksum database)
RUN GOBIN=/out go install -trimpath -ldflags "-s -w" github.com/nats-io/nats-server/v2@${NATS_SERVER_VERSION}

FROM alpine:${ALPINE_VERSION}
ARG TARGETARCH
RUN apk add --no-cache bash mosquitto
COPY --from=go /out/ /usr/local/bin/
COPY bin/tedge-${TARGETARCH} /usr/local/bin/tedge
COPY run.sh /bench/run.sh
WORKDIR /bench
ENV TEDGE=/usr/local/bin/tedge \
    NATS_SERVER=/usr/local/bin/nats-server \
    MOSQUITTO=/usr/sbin/mosquitto \
    BROKERBENCH=/usr/local/bin/brokerbench
ENTRYPOINT ["/bench/run.sh", "/results"]
