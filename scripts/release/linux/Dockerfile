# The toolchain `make release` builds the Linux program with: Debian 11, so
# the program runs on glibc 2.31 and newer (RHEL and Rocky Linux 9 have
# 2.34). The rust:1-bullseye image no longer follows new Rust releases, so
# Rust comes from rustup on the same base that image used.
FROM buildpack-deps:bullseye
ENV RUSTUP_HOME=/usr/local/rustup PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | CARGO_HOME=/usr/local/cargo sh -s -- -y \
        --profile minimal --default-toolchain stable --no-modify-path \
    && chmod -R a+w /usr/local/rustup /usr/local/cargo \
    && rustc --version && ldd --version | head -n1
