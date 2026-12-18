# make          build Floe for this system (target/release/floe)
# make update   update the dependencies within Cargo.toml's versions
# make test     run the tests
# make static   build a fully static Linux program (dist/floe-linux-x86_64-static,
#               musl, in Docker). It runs on any Linux, but its settings
#               window cannot open: the window needs the system's X11,
#               Wayland and OpenGL libraries, which a static program cannot load.
# make release  build the release programs into dist/, in a Debian 12
#               container (Docker), with SHA256SUMS: floe-linux-x86_64 (glibc
#               2.35 and newer), floe-linux-x86_64-static and
#               floe-windows-x86_64.exe (only Windows' own DLLs, the C runtime
#               linked in). The macOS programs are built by CI for each
#               published release.

COMMIT := $(shell git rev-parse --short HEAD 2>/dev/null)
IMAGE := floe-release:$(shell sha256sum scripts/release/Dockerfile | cut -c1-12)
DIST := dist

.PHONY: all build update test static release clean image

all: build

build:
	FLOE_COMMIT=$(COMMIT) cargo build --release -p floe

update:
	cargo update

test:
	cargo test

# Runs a shell command in the release container, the sources read-only.
IN_DOCKER = docker run --rm -u $$(id -u):$$(id -g) -e HOME=/tmp \
	-e CARGO_HOME=/out/cargo -e CARGO_TARGET_DIR=/out -e FLOE_COMMIT=$(COMMIT) \
	-e CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C target-feature=+crt-static" \
	-e CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-C target-feature=+crt-static" \
	-v "$(CURDIR)":/src:ro -v "$(CURDIR)/target/release-docker":/out -w /src $(IMAGE)

image:
	docker image inspect $(IMAGE) >/dev/null 2>&1 || docker build -t $(IMAGE) scripts/release
	mkdir -p $(DIST) target/release-docker

static: image
	$(IN_DOCKER) cargo build --release -p floe --target x86_64-unknown-linux-musl
	cp target/release-docker/x86_64-unknown-linux-musl/release/floe $(DIST)/floe-linux-x86_64-static

release: static
	$(IN_DOCKER) sh -c 'cargo build --release -p floe && cargo build --release -p floe --target x86_64-pc-windows-gnu'
	cp target/release-docker/release/floe $(DIST)/floe-linux-x86_64
	cp target/release-docker/x86_64-pc-windows-gnu/release/floe.exe $(DIST)/floe-windows-x86_64.exe
	cd $(DIST) && sha256sum floe-linux-x86_64 floe-linux-x86_64-static floe-windows-x86_64.exe > SHA256SUMS
	@cat $(DIST)/SHA256SUMS

clean:
	cargo clean
	rm -f $(DIST)/floe-linux-x86_64 $(DIST)/floe-linux-x86_64-static $(DIST)/floe-windows-x86_64.exe $(DIST)/SHA256SUMS
