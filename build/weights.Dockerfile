FROM busybox:musl AS shell
FROM scratch
ARG GGUF=model.gguf
ARG WEIGHTS_PATH=/weights/model.gguf
COPY --from=shell /bin/busybox /busybox
COPY ${GGUF} ${WEIGHTS_PATH}
