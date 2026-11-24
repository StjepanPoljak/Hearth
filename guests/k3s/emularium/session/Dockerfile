# An Emularium session: Emularium, its boards and schematic editor, noVNC
# and websockify from Alpine's packages, and the session's own front
# (front.py, page.html) and emulator loop. One image for all the
# containers of a session pod (session.yaml, or one the hub makes in podman).
#
# Its build context holds Emularium's committed sources in src/ and this
# directory in session/. From the repository root:
#
#   rm -rf build/emularium-session && mkdir -p build/emularium-session/src
#   git -C ~/Projects/Emularium archive HEAD | tar -x -C build/emularium-session/src
#   cp -r guests/k3s/emularium/session build/emularium-session/
#   docker build -t emularium-session:1 -f guests/k3s/emularium/session/Dockerfile build/emularium-session
#
# (DOCKER_BUILDKIT=0 without buildx.) Then save it into the k3s image with
# nginx (see guests/k3s/Dockerfile), or load it into podman for the hub
# (../README.md).

FROM rust:1.99-alpine3.22 AS build
WORKDIR /src
COPY src/ .
RUN cargo build --release --locked

FROM alpine:3.22
RUN apk add --no-cache python3 websockify novnc
COPY --from=build /src/target/release/emularium /usr/local/bin/emularium
COPY --from=build /src/boards /opt/emularium/boards
COPY --from=build /src/tools/schematic.py /opt/emularium/tools/schematic.py
COPY --from=build /src/tools/schematic /opt/emularium/tools/schematic
COPY session/front.py session/page.html /opt/session/
COPY session/emulator-loop /usr/local/bin/emulator-loop
RUN chmod 755 /usr/local/bin/emulator-loop /opt/session/front.py && \
    chmod -R go-w /opt
CMD ["python3", "/opt/session/front.py"]
