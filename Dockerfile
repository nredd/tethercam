# syntax=docker/dockerfile:1
FROM gcr.io/distroless/cc-debian13
ARG TARGETARCH
COPY dist/${TARGETARCH}/tethercam /tethercam
EXPOSE 8080/tcp 8554/tcp 3702/udp
VOLUME ["/config"]
ENTRYPOINT ["/tethercam"]
CMD ["run", "--config", "/config/tethercam.toml"]
