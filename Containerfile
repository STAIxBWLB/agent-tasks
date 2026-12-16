# Build context: verified release archives extracted into amd64/ and arm64/.
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
ARG TARGETARCH
COPY --chmod=0755 ${TARGETARCH}/atask /usr/local/bin/atask
COPY --chmod=0644 ${TARGETARCH}/LICENSE /usr/share/doc/atask/LICENSE
WORKDIR /workspace
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/atask"]
