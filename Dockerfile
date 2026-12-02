# Server image assembled from the x86_64 musl binary published by the release
# workflow, so the image never recompiles the project.
FROM alpine:3 AS download

ARG VERSION=nightly

RUN apk add --no-cache curl xz && \
    curl -fsSL -o /tmp/bore.tar.xz \
      "https://github.com/zydou/bore/releases/download/${VERSION}/bore-x86_64-unknown-linux-musl.tar.xz" && \
    mkdir -p /out && \
    tar -xJf /tmp/bore.tar.xz -C /out

FROM gcr.io/distroless/static:nonroot
COPY --from=download /out/bore /usr/bin/bore
ENTRYPOINT ["/usr/bin/bore"]
CMD ["server"]
