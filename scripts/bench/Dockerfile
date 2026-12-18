# One image for every role in the cursor latency benchmark: X11 server and
# client displays (Xvfb), a headless Sway server for Lan Mouse, the three
# tools from their official release assets, and the injector and observer.
FROM ubuntu:26.04

ARG DEBIAN_FRONTEND=noninteractive

ARG FLOE_VERSION=v0.1.1
ARG FLOE_SHA256=6831b695b4c3dd9dbe87aa09fdde7cf851f29ea3cd68a7a35b9efe67374915da
ARG DESKFLOW_VERSION=1.27.0
ARG DESKFLOW_SHA256=b8972871a0a1d9958968696bceafb28571ad50d17b2d35ae8149a95a28fd7fa3
ARG LANMOUSE_VERSION=v0.11.0
ARG LANMOUSE_SHA256=c43d211ec1af3eaea0cd585ac5c415776000355c3fcb9742fa2513f32dab55ba
ARG WLR_PROTOCOLS_COMMIT=1106a4a1c57562ddd438c547da4c0d6dc150d624
ARG WLR_VPTR_SHA256=3ff6d540be0bc5228195bf072bde42117ea17945a5c2061add5d3cf97d6bb524

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl iproute2 procps stress-ng python3 openssl \
        xvfb xinput x11-xserver-utils xdotool \
        sway libwayland-bin libwayland-dev \
        gcc libc6-dev libx11-dev libxi-dev libxtst-dev \
        libadwaita-1-0 libgtk-4-1 libxtst6 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /opt/dl
RUN set -eu; \
    curl -fsSLo floe "https://github.com/jollaman999/floe/releases/download/${FLOE_VERSION}/floe-linux-x86_64"; \
    echo "${FLOE_SHA256}  floe" | sha256sum -c -; \
    install -m755 floe /usr/local/bin/floe; \
    curl -fsSLo deskflow.deb "https://github.com/deskflow/deskflow/releases/download/v${DESKFLOW_VERSION}/deskflow-${DESKFLOW_VERSION}-ubuntu-resolute-x86_64.deb"; \
    echo "${DESKFLOW_SHA256}  deskflow.deb" | sha256sum -c -; \
    apt-get update; apt-get install -y --no-install-recommends ./deskflow.deb; rm -rf /var/lib/apt/lists/*; \
    curl -fsSLo lan-mouse "https://github.com/feschber/lan-mouse/releases/download/${LANMOUSE_VERSION}/lan-mouse-linux-x86_64"; \
    echo "${LANMOUSE_SHA256}  lan-mouse" | sha256sum -c -; \
    install -m755 lan-mouse /usr/local/bin/lan-mouse; \
    curl -fsSLo wlr-virtual-pointer-unstable-v1.xml \
        "https://gitlab.freedesktop.org/wlroots/wlr-protocols/-/raw/${WLR_PROTOCOLS_COMMIT}/unstable/wlr-virtual-pointer-unstable-v1.xml"; \
    echo "${WLR_VPTR_SHA256}  wlr-virtual-pointer-unstable-v1.xml" | sha256sum -c -; \
    rm -f floe deskflow.deb lan-mouse

COPY src/ /opt/bench/src/
WORKDIR /opt/bench/src
RUN set -eu; \
    wayland-scanner client-header /opt/dl/wlr-virtual-pointer-unstable-v1.xml vptr.h; \
    wayland-scanner private-code /opt/dl/wlr-virtual-pointer-unstable-v1.xml vptr.c; \
    cc -O2 -Wall -o /usr/local/bin/inject-x11 inject_x11.c -lX11 -lXtst; \
    cc -O2 -Wall -o /usr/local/bin/inject-wl inject_wl.c vptr.c -lwayland-client; \
    cc -O2 -Wall -o /usr/local/bin/observe-x11 observe_x11.c -lX11 -lXi

WORKDIR /root
