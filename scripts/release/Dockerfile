# The toolchain `make release` and `make static` build with: Debian 12, so
# the Linux program runs on glibc 2.35 and newer; musl for the fully static
# Linux program; MinGW for the Windows one.
FROM rust:1-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends mingw-w64 musl-tools \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-pc-windows-gnu x86_64-unknown-linux-musl
