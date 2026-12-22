# The toolchain `make release` and `make static` build with: Debian 12, with
# musl for the fully static Linux program and MinGW for the Windows one. The
# Linux programs of a release are built in linux/Dockerfile instead (glibc 2.31).
FROM rust:1-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends mingw-w64 musl-tools \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-pc-windows-gnu x86_64-unknown-linux-musl
# The Windows ARM64 program is built with llvm-mingw (clang, lld and its
# windres), a release fixed by version and checked against its SHA-256. Its
# tools come after MinGW's on PATH, so the x86_64 program is still built with
# MinGW's.
ARG LLVM_MINGW_VERSION=20261215
ARG LLVM_MINGW_SHA256=7f4e94c4c3a22644d55d161c15c3c0cb4aae2373a83af87e460bb8c0af7058be
RUN name=llvm-mingw-$LLVM_MINGW_VERSION-ucrt-ubuntu-22.04-x86_64 \
    && curl -fsSL -o /tmp/$name.tar.xz \
        https://github.com/mstorsjo/llvm-mingw/releases/download/$LLVM_MINGW_VERSION/$name.tar.xz \
    && echo "$LLVM_MINGW_SHA256  /tmp/$name.tar.xz" | sha256sum -c - \
    && mkdir /opt/llvm-mingw \
    && tar -xJf /tmp/$name.tar.xz -C /opt/llvm-mingw --strip-components=1 \
    && rm /tmp/$name.tar.xz \
    && rustup target add aarch64-pc-windows-gnullvm
ENV PATH=$PATH:/opt/llvm-mingw/bin
