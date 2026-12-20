# What `make sign-windows` signs the Windows program with: osslsigncode
# (Authenticode) on Debian 12. A tool of the release only: nothing of it
# goes into what is released. The certificate and key are mounted read-only
# when it runs and are never part of the image.
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends osslsigncode ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && osslsigncode --version
