# syntax=docker/dockerfile:1.4

FROM golang:1.27.4@sha256:6c84d962396dfb090cedb41e7ec9e9f979888641bb159a317a2bcb11c4f99bd5 AS builder
WORKDIR /workspace/runtime-operator

# dependencies cache
COPY go.mod go.sum ./
RUN go mod download

# source code
COPY . .
RUN CGO_ENABLED=0 go build -o /go/bin/runtime-operator ./cmd

FROM cgr.dev/chainguard/static:latest@sha256:9616212efb30553fb3426d2ce6dc82ff0c0199b209052683a76401331b654b80 AS release
COPY --from=builder /go/bin/runtime-operator /usr/local/bin/runtime-operator
ENTRYPOINT ["/usr/local/bin/runtime-operator"]
