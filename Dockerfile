# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
FROM gcr.io/distroless/cc-debian13@sha256:d3060f1f46d2e4b2e11b5dfc1244df4402ec9f3e3cc2ecca5eae6bd1ee76890a
ARG TARGETARCH
COPY dist/${TARGETARCH}/tethercam /tethercam
EXPOSE 8080/tcp 8554/tcp 3702/udp
VOLUME ["/config"]
ENTRYPOINT ["/tethercam"]
CMD ["run", "--config", "/config/tethercam.toml"]
