# make          build Floe for this system (target/release/floe), as a
#               development build: its updates do not check the release
#               signature (the `dev` feature, see app/src/update.rs)
# make update   update the dependencies within Cargo.toml's versions
# make test     run the tests
# make static   build a fully static Linux program (dist/floe-linux-x86_64-static,
#               musl, in Docker). It runs on any Linux, but its settings
#               window cannot open: the window needs the system's X11,
#               Wayland and OpenGL libraries, which a static program cannot load.
# make release  publish the release of the version in Cargo.toml, once its
#               tag is on HEAD and pushed: builds floe-linux-x86_64 (glibc
#               2.31 and newer, RHEL 9 included) in a Debian 11 container and
#               floe-windows-x86_64.exe (only Windows' own DLLs, the C runtime
#               linked in) in a Debian 12 one (Docker), both into dist/, wraps the Linux program into a .deb and an
#               .rpm (packaging/linux/build.sh, needs dpkg-deb and rpmbuild),
#               takes the macOS programs CI built for the tag, writes and signs
#               SHA256SUMS, and creates the GitHub release with all of them.
#               RELEASE_NOTES names the notes file.

COMMIT := $(shell git rev-parse --short HEAD 2>/dev/null)
IMAGE := floe-release:$(shell sha256sum scripts/release/Dockerfile | cut -c1-12)
LINUX_IMAGE := floe-release-linux:$(shell sha256sum scripts/release/linux/Dockerfile | cut -c1-12)
DIST := dist

.PHONY: all build update test static release release-check sign clean image packages

all: build

build:
	FLOE_COMMIT=$(COMMIT) cargo build --release -p floe --features dev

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
# The same in the Linux release container, with its own target directory, as
# its glibc is older than the other container's.
IN_LINUX_DOCKER = docker run --rm -u $$(id -u):$$(id -g) -e HOME=/tmp \
	-e CARGO_HOME=/out/cargo -e CARGO_TARGET_DIR=/out -e FLOE_COMMIT=$(COMMIT) \
	-v "$(CURDIR)":/src:ro -v "$(CURDIR)/target/release-docker-linux":/out -w /src $(LINUX_IMAGE)

image:
	docker image inspect $(IMAGE) >/dev/null 2>&1 || docker build -t $(IMAGE) scripts/release
	docker image inspect $(LINUX_IMAGE) >/dev/null 2>&1 || docker build -t $(LINUX_IMAGE) scripts/release/linux
	mkdir -p $(DIST) target/release-docker target/release-docker-linux

static: image
	$(IN_DOCKER) cargo build --release -p floe --target x86_64-unknown-linux-musl
	cp target/release-docker/x86_64-unknown-linux-musl/release/floe $(DIST)/floe-linux-x86_64-static

# RELEASE_SIGNING_KEY is the private half of the release key, the PKCS#8 PEM
# file `openssl genpkey -algorithm ed25519` writes (here a link to the key
# tunnel-manager's releases are signed with). It is read by
# app/examples/releasesign.rs and nothing else, on this computer only, and is
# never copied into the tree or anywhere else.
RELEASE_SIGNING_KEY ?= $(HOME)/floe/floe-jolla.key
# The notes of the release, a Markdown file.
RELEASE_NOTES ?=
REPO := jollaman999/floe
# The GitHub account the release is made as.
GH_USER ?= jollaman999
VERSION := $(shell sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$$/\1/p' Cargo.toml)
TAG := v$(VERSION)
# The Linux packages packaging/linux/build.sh makes from floe-linux-x86_64.
LINUX_PACKAGES := floe_$(VERSION)_amd64.deb floe-$(VERSION)-1.x86_64.rpm
RELEASE_FILES := floe-linux-x86_64 floe-windows-x86_64.exe floe-macos-aarch64 floe-macos-x86_64 $(LINUX_PACKAGES)
SIGN = FLOE_COMMIT=$(COMMIT) cargo run -q --release -p floe --example releasesign --

# release-check looks at everything a release needs before anything is
# built: the signing key, the version, the tag, the notes and the tools the
# Linux packages are built with. The tag is v
# and the version in Cargo.toml, the version the programs say they are. It
# has to be on HEAD and pushed, as CI builds the macOS programs from it; a
# commit tagged with another v tag is refused first, as either the version
# was not moved or the tag is on the wrong commit. Last, the signing tool
# refuses a key that is not the one the program checks releases against.
release-check:
	@if [ ! -f "$(RELEASE_SIGNING_KEY)" ]; then \
		echo "no signing key at $(RELEASE_SIGNING_KEY): a release is not made unsigned; set RELEASE_SIGNING_KEY to where the key is" >&2; \
		exit 1; \
	fi; \
	if [ -z "$(VERSION)" ]; then \
		echo "no version in [workspace.package] of Cargo.toml: the tag a release is signed under is v and that version" >&2; \
		exit 1; \
	fi; \
	head_tags=$$(git tag --list 'v*' --points-at HEAD); \
	if [ -n "$$head_tags" ] && ! printf '%s\n' "$$head_tags" | grep -qxF "$(TAG)"; then \
		echo "Cargo.toml says $(VERSION), so the release would be signed as $(TAG), and this commit is tagged" $$head_tags \
			"instead: the release would go up under a tag it was not signed for; move the version or the tag" >&2; \
		exit 1; \
	fi; \
	if [ -z "$$head_tags" ]; then \
		echo "HEAD is not tagged $(TAG): tag it and push the tag, so CI builds the macOS programs from it" >&2; \
		exit 1; \
	fi; \
	remote=$$(git ls-remote origin "refs/tags/$(TAG)^{}" "refs/tags/$(TAG)" | sort -k2 -r | head -n1 | cut -f1); \
	if [ "$$remote" != "$$(git rev-parse HEAD)" ]; then \
		echo "$(TAG) on origin is not HEAD ($${remote:-not pushed}): push the tag, so CI builds the macOS programs from it" >&2; \
		exit 1; \
	fi; \
	if [ -z "$(RELEASE_NOTES)" ] || [ ! -f "$(RELEASE_NOTES)" ]; then \
		echo "RELEASE_NOTES names no file: give the release notes as make release RELEASE_NOTES=<file>" >&2; \
		exit 1; \
	fi; \
	for t in dpkg-deb rpmbuild; do \
		command -v $$t >/dev/null || { echo "$$t is needed to build the Linux packages" >&2; exit 1; }; \
	done
	$(SIGN) --check "$(RELEASE_SIGNING_KEY)" $(TAG)

# sign signs $(DIST)/SHA256SUMS into $(DIST)/SHA256SUMS.sig as $(TAG); its
# first line has to be "# floe $(TAG)". SHA256SUMS is taken away when signing
# fails: checksums without a signature make a release no update installs.
sign:
	$(SIGN) "$(RELEASE_SIGNING_KEY)" $(DIST)/SHA256SUMS $(TAG) || { rm -f $(DIST)/SHA256SUMS; exit 1; }

# release builds the Linux and Windows programs and the .deb and .rpm of the
# Linux one while CI builds the macOS ones for the tag, waits for that run and
# takes its two programs, writes SHA256SUMS for all six files with the
# version line "# floe vX.Y.Z" first (a comment, so sha256sum -c and shasum -c
# read the file as before), signs it, and creates the release with everything
# at once. Nothing goes up unsigned.
release: release-check image
	rm -f $(addprefix $(DIST)/,$(RELEASE_FILES) SHA256SUMS SHA256SUMS.sig)
	$(IN_LINUX_DOCKER) cargo build --release -p floe
	$(IN_DOCKER) cargo build --release -p floe --target x86_64-pc-windows-gnu
	cp target/release-docker-linux/release/floe $(DIST)/floe-linux-x86_64
	cp target/release-docker/x86_64-pc-windows-gnu/release/floe.exe $(DIST)/floe-windows-x86_64.exe
	packaging/linux/build.sh $(VERSION) $(DIST)/floe-linux-x86_64 $(DIST)
	@export GH_TOKEN=$$(gh auth token -u $(GH_USER)) || exit 1; \
	sha=$$(git rev-parse HEAD); run=; tries=0; \
	while :; do \
		run=$$(gh run list -R $(REPO) --workflow macos.yml --event push --commit $$sha \
			--json databaseId,headBranch --jq '.[] | select(.headBranch == "$(TAG)") | .databaseId' | head -n1); \
		[ -n "$$run" ] && break; \
		tries=$$((tries + 1)); \
		if [ $$tries -ge 30 ]; then echo "no macOS run for $(TAG) on $(REPO) after 5 minutes" >&2; exit 1; fi; \
		sleep 10; \
	done; \
	echo "waiting for the macOS run $$run of $(TAG)"; \
	gh run watch $$run -R $(REPO) --exit-status >/dev/null || { echo "the macOS run $$run failed" >&2; exit 1; }; \
	for arch in aarch64 x86_64; do \
		gh run download $$run -R $(REPO) -n floe-macos-$$arch -D $(DIST) || exit 1; \
	done
	{ printf '# floe %s\n' $(TAG) && cd $(DIST) && sha256sum $(RELEASE_FILES); } > $(DIST)/SHA256SUMS || { rm -f $(DIST)/SHA256SUMS; exit 1; }
	$(MAKE) --no-print-directory sign
	@cat $(DIST)/SHA256SUMS
	@GH_TOKEN=$$(gh auth token -u $(GH_USER)) gh release create $(TAG) -R $(REPO) --verify-tag \
		--title "Floe $(TAG)" --notes-file "$(RELEASE_NOTES)" \
		$(addprefix $(DIST)/,$(RELEASE_FILES) SHA256SUMS SHA256SUMS.sig)
	$(MAKE) --no-print-directory packages

# packages puts the release $(TAG) into the Homebrew tap, the Scoop bucket,
# winget (a pull request) and the AUR, and commits the manifests under
# packaging/; see packaging/publish.sh. Run it alone to retry a failed step.
packages:
	GH_USER=$(GH_USER) packaging/publish.sh $(VERSION)

clean:
	cargo clean
	rm -f $(addprefix $(DIST)/,$(RELEASE_FILES) floe-linux-x86_64-static SHA256SUMS SHA256SUMS.sig)
