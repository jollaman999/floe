# The toolchain `make release` and `make static` build with: Debian 12, with
# musl for the fully static Linux program and MinGW for the Windows one. The
# Linux program of a release is built in linux/Dockerfile instead (glibc 2.31).
FROM rust:1-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends mingw-w64 musl-tools \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-pc-windows-gnu x86_64-unknown-linux-musl
