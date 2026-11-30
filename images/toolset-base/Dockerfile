FROM alpine:3.21
ARG TARGETARCH
COPY toolset-runtime-linux-musl-${TARGETARCH} /usr/local/bin/toolset-runtime
RUN chmod +x /usr/local/bin/toolset-runtime
ENTRYPOINT ["toolset-runtime"]
