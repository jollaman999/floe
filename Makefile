# make          build Floe for this system (target/release/floe), as a
#               development build: its updates do not check the release
#               signature (the `dev` feature, see app/src/update.rs). On
#               Linux it carries libxkbcommon for systems without it, built
#               once into target/xkb (scripts/xkb/xkb.py; needs python3,
#               bison and, the first time, the network). Where that cannot
#               be done it says why and builds without.
# make update   update the dependencies within Cargo.toml's versions, list
#               the crates with a new major version (not taken), and move the
#               libxkbcommon carried to its newest version
#               (scripts/xkb/sources, THIRD-PARTY-LICENSES) once it proved to
#               be the published one, and to build and run on glibc 2.31 (in
#               the Linux release container, Docker)
# make test     run the tests
# make binaries build the Linux and Windows programs of a release, x86_64
#               and ARM64, into dist/ as make release does, and nothing more.
#               It stops where the Linux ones cannot carry libxkbcommon.
# make static   build a fully static Linux program (dist/floe-linux-x86_64-static,
#               musl, in Docker). It runs on any Linux, but its settings
#               window cannot open: the window needs the system's X11,
#               Wayland and OpenGL libraries, which a static program cannot load.
# make release  publish the release of the version in Cargo.toml, once its
#               tag is on HEAD and pushed: builds floe-linux-x86_64 and
#               floe-linux-aarch64 (glibc 2.31 and newer, RHEL 9 included) in
#               a Debian 11 container and floe-windows-x86_64.exe and
#               floe-windows-aarch64.exe (only Windows' own DLLs: the C
#               runtime linked in, or Windows' own UCRT on ARM64) in a
#               Debian 12 one (Docker), all into dist/ (make binaries),
#               signs the Windows ones with Floe's own certificate
#               (Authenticode, osslsigncode in Docker), wraps each Linux
#               program into a .deb and an .rpm (packaging/linux/build.sh,
#               needs dpkg-deb and rpmbuild),
#               takes the macOS programs and Floe.app bundles CI built for
#               the tag and signs them with Floe's own certificate
#               (rcodesign, fetched into target/tools when it is not
#               installed), zips each bundle, writes and signs SHA256SUMS,
#               and creates the GitHub release with all of them.
#               RELEASE_NOTES names the notes file.

COMMIT := $(shell git rev-parse --short HEAD 2>/dev/null)
IMAGE := floe-release:$(shell sha256sum scripts/release/Dockerfile | cut -c1-12)
LINUX_IMAGE := floe-release-linux:$(shell sha256sum scripts/release/linux/Dockerfile | cut -c1-12)
SIGN_IMAGE := floe-release-sign:$(shell sha256sum scripts/release/sign/Dockerfile | cut -c1-12)
DIST := dist

.PHONY: all build update xkb-check test static binaries release release-check sign sign-macos sign-windows clean image linux-image packages

all: build

BUILD = FLOE_COMMIT=$(COMMIT) cargo build --release -p floe --features dev

# The libraries go into a build for the systems the Linux release is for. An
# archive that is not the one scripts/xkb/sources names stops it.
build:
	@host=$$(rustc -vV | sed -n 's/^host: //p'); \
	case "$$host" in x86_64-*-linux-gnu|aarch64-*-linux-gnu) \
		arch=$${host%%-*}; \
		[ -e target/xkb/$$arch/made-from ] || echo "building the libxkbcommon Floe carries, into target/xkb"; \
		why=$$(python3 -I scripts/xkb/xkb.py build target/xkb $$arch 2>&1); \
		case $$? in \
			0) export FLOE_XKB_LIBS="$(CURDIR)/target/xkb" ;; \
			4) printf '%s\n' "$$why" >&2; exit 1 ;; \
			*) echo "warning: this build does not carry libxkbcommon for systems without it:" \
				"$$(printf '%s\n' "$$why" | tail -n1)" >&2 ;; \
		esac ;; \
	esac; \
	echo '$(BUILD)'; \
	$(BUILD)

update:
	cargo update
	@python3 -I scripts/new-majors.py
	@python3 -I scripts/xkb/xkb.py update target/xkb \
		$(MAKE) --no-print-directory xkb-check XKB_SOURCES={}

# Builds the libraries the file $(XKB_SOURCES) names, for both architectures
# in the Linux release container, and checks that they run on its glibc.
xkb-check: linux-image
	$(IN_LINUX_DOCKER) python3 -I scripts/xkb/xkb.py build /out/xkb-check x86_64 aarch64 --sources=$(XKB_SOURCES)
	$(IN_LINUX_DOCKER) python3 -I scripts/xkb/xkb.py check /out/xkb-check x86_64 aarch64

test:
	cargo test

# Runs a shell command in the release container, the sources read-only.
# FLOE_PACKAGE_METADATA puts the .note.package into the Linux programs
# released (app/build.rs); the linkers of both containers take it, but for
# the ARM64 Linux program, which goes without. The ARM64 Windows program is
# linked by llvm-mingw's clang and lld; it takes the C runtime from Windows'
# own UCRT, so it needs no crt-static, and build.rs runs llvm-mingw's
# windres for it. WINDOWS_SIGNER, which only `release` gives, is the SHA-256
# of the certificate the Windows programs are signed with: such a program
# puts only a file with that signature in place as the input helper
# (app/src/signer.rs).
IN_DOCKER = docker run --rm -u $$(id -u):$$(id -g) -e HOME=/tmp \
	-e CARGO_HOME=/out/cargo -e CARGO_TARGET_DIR=/out -e FLOE_COMMIT=$(COMMIT) \
	-e FLOE_PACKAGE_METADATA=1 \
	$(if $(WINDOWS_SIGNER),-e FLOE_WINDOWS_SIGNER=$(WINDOWS_SIGNER)) \
	-e CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C target-feature=+crt-static" \
	-e CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-C target-feature=+crt-static" \
	-e CARGO_TARGET_AARCH64_PC_WINDOWS_GNULLVM_LINKER=aarch64-w64-mingw32-clang \
	-v "$(CURDIR)":/src:ro -v "$(CURDIR)/target/release-docker":/out -w /src $(IMAGE)
# The same in the Linux release container, with its own target directory, as
# its glibc is older than the other container's. The ARM64 program is linked
# by Debian 11's cross compiler, against its arm64 glibc 2.31. FLOE_XKB_LIBS
# is where `binaries` puts the libraries both programs carry; app/build.rs
# ends the build where they are not there.
IN_LINUX_DOCKER = docker run --rm -u $$(id -u):$$(id -g) -e HOME=/tmp \
	-e CARGO_HOME=/out/cargo -e CARGO_TARGET_DIR=/out -e FLOE_COMMIT=$(COMMIT) \
	-e FLOE_PACKAGE_METADATA=1 -e FLOE_XKB_LIBS=/out/xkb \
	-e CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
	-v "$(CURDIR)":/src:ro -v "$(CURDIR)/target/release-docker-linux":/out -w /src $(LINUX_IMAGE)

image: linux-image
	docker image inspect $(IMAGE) >/dev/null 2>&1 || docker build -t $(IMAGE) scripts/release
	mkdir -p $(DIST) target/release-docker

linux-image:
	docker image inspect $(LINUX_IMAGE) >/dev/null 2>&1 || docker build -t $(LINUX_IMAGE) scripts/release/linux
	mkdir -p target/release-docker-linux

static: image
	$(IN_DOCKER) cargo build --release -p floe --target x86_64-unknown-linux-musl
	cp target/release-docker/x86_64-unknown-linux-musl/release/floe $(DIST)/floe-linux-x86_64-static

# RELEASE_SIGNING_KEY is the private half of the release key, the PKCS#8 PEM
# file `openssl genpkey -algorithm ed25519` writes (here a copy of the key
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
# The Linux packages packaging/linux/build.sh makes from floe-linux-x86_64
# and floe-linux-aarch64.
LINUX_PACKAGES := floe_$(VERSION)_amd64.deb floe-$(VERSION)-1.x86_64.rpm \
	floe_$(VERSION)_arm64.deb floe-$(VERSION)-1.aarch64.rpm
# The Linux and Windows programs, built here.
BINARIES := floe-linux-x86_64 floe-linux-aarch64 floe-windows-x86_64.exe floe-windows-aarch64.exe
# The macOS programs alone stay for the updates of Floe 0.1, which take
# them; newer ones on macOS update to the zipped Floe.app.
MACOS_APPS := floe-macos-aarch64.app.zip floe-macos-x86_64.app.zip
RELEASE_FILES := $(BINARIES) floe-macos-aarch64 floe-macos-x86_64 $(MACOS_APPS) $(LINUX_PACKAGES)
SIGN = FLOE_COMMIT=$(COMMIT) cargo run -q --release -p floe --example releasesign --

# The macOS programs are signed with Floe's own certificate, self-signed
# (RSA, made once with openssl, with the code signing purpose), and its key,
# both kept on this computer like the release key. macOS ties the
# Accessibility permission to that certificate rather than to the program's
# hash, so an update keeps the permission; another certificate makes every
# Mac user allow Floe again. It is not Apple's: the download warning stays.
MACOS_SIGNING_KEY ?= $(HOME)/floe/floe-codesign.key
MACOS_SIGNING_CERT ?= $(HOME)/floe/floe-codesign.crt
MACOS_IDENTIFIER := io.github.jollaman999.floe
# rcodesign signs Mach-O programs on Linux. When none is installed, the one
# of apple-codesign RCODESIGN_VERSION is fetched into target/tools, checked
# against RCODESIGN_SHA256 (x86_64 Linux only).
RCODESIGN_VERSION := 0.29.0
RCODESIGN_SHA256 := dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002
RCODESIGN_NAME := apple-codesign-$(RCODESIGN_VERSION)-x86_64-unknown-linux-musl
RCODESIGN ?= $(or $(shell command -v rcodesign 2>/dev/null),target/tools/rcodesign)

target/tools/rcodesign:
	@if [ "$$(uname -sm)" != "Linux x86_64" ]; then \
		echo "no rcodesign: install it (apple-codesign, https://github.com/indygreg/apple-platform-rs) and give its path as RCODESIGN=" >&2; \
		exit 1; \
	fi
	mkdir -p target/tools
	curl -fsSL -o target/tools/$(RCODESIGN_NAME).tar.gz \
		https://github.com/indygreg/apple-platform-rs/releases/download/apple-codesign%2F$(RCODESIGN_VERSION)/$(RCODESIGN_NAME).tar.gz
	@echo "$(RCODESIGN_SHA256)  target/tools/$(RCODESIGN_NAME).tar.gz" | sha256sum -c --quiet || { \
		rm -f target/tools/$(RCODESIGN_NAME).tar.gz; \
		echo "the rcodesign download is not the one checked before (RCODESIGN_SHA256)" >&2; \
		exit 1; \
	}
	tar -xzf target/tools/$(RCODESIGN_NAME).tar.gz -C target/tools --strip-components=1 $(RCODESIGN_NAME)/rcodesign
	rm -f target/tools/$(RCODESIGN_NAME).tar.gz
	target/tools/rcodesign --version

# release-check looks at everything a release needs before anything is
# built: the signing key, the version, the tag, the notes and the tools the
# Linux packages are built with. The programs are built from the files here,
# not from the commit: a tracked file changed since HEAD is refused, or the
# release would hold what no tag names, and the macOS programs, which CI
# builds, would be of another source. The tag is v
# and the version in Cargo.toml, the version the programs say they are. It
# has to be on HEAD and pushed, as CI builds the macOS programs from it; a
# commit tagged with another v tag is refused first, as either the version
# was not moved or the tag is on the wrong commit. Last, the signing tool
# refuses a key that is not the one the program checks releases against.
# The macOS signing certificate has to be there, valid, and the key's.
release-check: $(RCODESIGN)
	@if [ ! -f "$(RELEASE_SIGNING_KEY)" ]; then \
		echo "no signing key at $(RELEASE_SIGNING_KEY): a release is not made unsigned; set RELEASE_SIGNING_KEY to where the key is" >&2; \
		exit 1; \
	fi; \
	if [ -z "$(VERSION)" ]; then \
		echo "no version in [workspace.package] of Cargo.toml: the tag a release is signed under is v and that version" >&2; \
		exit 1; \
	fi; \
	changed=$$(git status --porcelain --untracked-files=no) || exit 1; \
	if [ -n "$$changed" ]; then \
		printf '%s\n' "files are changed and not committed: the release would be built from them, not from $(TAG); commit them or put them back" "$$changed" >&2; \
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
	command -v python3 >/dev/null || { echo "python3 is needed for the Windows programs (scripts/release/system32.py)" >&2; exit 1; }; \
	for t in dpkg-deb rpmbuild; do \
		command -v $$t >/dev/null || { echo "$$t is needed to build the Linux packages" >&2; exit 1; }; \
	done; \
	command -v zip >/dev/null || { echo "zip is needed to zip the signed Floe.app" >&2; exit 1; }; \
	for f in "$(MACOS_SIGNING_KEY)" "$(MACOS_SIGNING_CERT)"; do \
		[ -f "$$f" ] || { echo "no $$f: the macOS programs are signed with it; set MACOS_SIGNING_KEY and MACOS_SIGNING_CERT to where they are" >&2; exit 1; }; \
	done; \
	openssl x509 -in "$(MACOS_SIGNING_CERT)" -noout -checkend 0 >/dev/null || { \
		echo "$(MACOS_SIGNING_CERT) has expired" >&2; exit 1; }; \
	if [ "$$(openssl pkey -in "$(MACOS_SIGNING_KEY)" -pubout)" != "$$(openssl x509 -in "$(MACOS_SIGNING_CERT)" -noout -pubkey)" ]; then \
		echo "$(MACOS_SIGNING_KEY) is not the key of $(MACOS_SIGNING_CERT)" >&2; \
		exit 1; \
	fi
	$(SIGN) --check "$(RELEASE_SIGNING_KEY)" $(TAG)

# sign signs $(DIST)/SHA256SUMS into $(DIST)/SHA256SUMS.sig as $(TAG); its
# first line has to be "# floe $(TAG)". SHA256SUMS is taken away when signing
# fails: checksums without a signature make a release no update installs.
sign:
	$(SIGN) "$(RELEASE_SIGNING_KEY)" $(DIST)/SHA256SUMS $(TAG) || { rm -f $(DIST)/SHA256SUMS; exit 1; }

# sign-macos signs $(DIST)/floe-macos-aarch64 and floe-macos-x86_64 in place
# with the macOS certificate, under the identifier the permission is given
# to, and checks the signatures. A program left unsigned is taken away.
# Then each Floe.app CI built (floe-macos-ARCH.app.tar.gz, a tar keeping the
# program's mode) is signed as a bundle, its identifier the bundle's own, the
# same, and zipped into floe-macos-ARCH.app.zip, the program and the seal of
# the bundle's files checked first; the tar goes, and a bundle left unsigned
# leaves no zip.
sign-macos: $(RCODESIGN)
	@for arch in aarch64 x86_64; do \
		f=$(DIST)/floe-macos-$$arch; \
		$(RCODESIGN) sign --pem-file "$(MACOS_SIGNING_CERT)" --pem-file "$(MACOS_SIGNING_KEY)" \
			--binary-identifier $(MACOS_IDENTIFIER) "$$f" \
			&& $(RCODESIGN) verify "$$f" || { rm -f "$$f"; echo "$$f not signed" >&2; exit 1; }; \
	done
	@for arch in aarch64 x86_64; do \
		tgz=$(DIST)/floe-macos-$$arch.app.tar.gz; zip=$(abspath $(DIST))/floe-macos-$$arch.app.zip; \
		work=$(DIST)/floe-macos-$$arch.app.d; \
		rm -rf "$$work" "$$zip" && mkdir -p "$$work" && tar -xzf "$$tgz" -C "$$work" \
			&& grep -q '<string>$(MACOS_IDENTIFIER)</string>' "$$work/Floe.app/Contents/Info.plist" \
			&& $(RCODESIGN) sign --pem-file "$(MACOS_SIGNING_CERT)" --pem-file "$(MACOS_SIGNING_KEY)" \
				"$$work/Floe.app" \
			&& $(RCODESIGN) verify "$$work/Floe.app/Contents/MacOS/floe" \
			&& test -f "$$work/Floe.app/Contents/_CodeSignature/CodeResources" \
			&& (cd "$$work" && zip -qryX "$$zip" Floe.app) \
			|| { rm -rf "$$work" "$$zip"; echo "$$tgz not signed" >&2; exit 1; }; \
		rm -rf "$$work" "$$tgz"; \
	done

# The Windows programs are signed (Authenticode) with the same certificate and
# key as the macOS ones. Windows shows the signature, its signer Floe, and
# checks that the program is unchanged, but does not trust the self-signed
# certificate unless it is added to the computer's trusted roots. The
# signature is timestamped (RFC 3161) so it stays valid after the
# certificate expires.
WINDOWS_SIGNING_KEY ?= $(MACOS_SIGNING_KEY)
WINDOWS_SIGNING_CERT ?= $(MACOS_SIGNING_CERT)
WINDOWS_TIMESTAMP_URL ?= http://timestamp.digicert.com
WINDOWS_PROGRAMS := $(DIST)/floe-windows-x86_64.exe $(DIST)/floe-windows-aarch64.exe

# sign-windows signs each of $(WINDOWS_PROGRAMS) in place with SHA-256, in the
# osslsigncode container (scripts/release/sign), the certificate and key
# mounted read-only, and checks the signature. Without the certificate or
# key the programs stay unsigned, with a warning, so others can still build.
# A timestamp server that does not answer leaves the signature without a
# timestamp, with a warning. A program left half signed is taken away.
sign-windows:
	@if [ ! -f "$(WINDOWS_SIGNING_KEY)" ] || [ ! -f "$(WINDOWS_SIGNING_CERT)" ]; then \
		echo "warning: no $(WINDOWS_SIGNING_KEY) or $(WINDOWS_SIGNING_CERT): $(WINDOWS_PROGRAMS) are not signed" >&2; \
		exit 0; \
	fi; \
	docker image inspect $(SIGN_IMAGE) >/dev/null 2>&1 || docker build -t $(SIGN_IMAGE) scripts/release/sign || exit 1; \
	in_sign_docker() { \
		docker run --rm -u $$(id -u):$$(id -g) \
			-v "$(abspath $(WINDOWS_SIGNING_CERT))":/sign/cert.pem:ro \
			-v "$(abspath $(WINDOWS_SIGNING_KEY))":/sign/key.pem:ro \
			-v "$(abspath $(DIST))":/dist -w /dist $(SIGN_IMAGE) "$$@"; \
	}; \
	sign() { \
		in_sign_docker osslsigncode sign -certs /sign/cert.pem -key /sign/key.pem -h sha256 \
			-n Floe -i https://github.com/$(REPO) "$$@" -in "$$f" -out "$$f.signed"; \
	}; \
	for p in $(WINDOWS_PROGRAMS); do \
		f=$$(basename "$$p"); \
		rm -f "$$p.signed"; \
		if ! sign -ts $(WINDOWS_TIMESTAMP_URL); then \
			rm -f "$$p.signed"; \
			sign || { rm -f "$$p" "$$p.signed"; echo "$$p not signed" >&2; exit 1; }; \
			echo "warning: timestamping at $(WINDOWS_TIMESTAMP_URL) failed: $$p is signed without a timestamp" >&2; \
		fi; \
		mv "$$p.signed" "$$p" \
			&& in_sign_docker osslsigncode verify -CAfile /sign/cert.pem \
				-TSA-CAfile /etc/ssl/certs/ca-certificates.crt -in "$$f" \
			|| { rm -f "$$p"; echo "$$p not signed" >&2; exit 1; }; \
	done

# binaries builds the Linux and Windows programs, x86_64 and ARM64, into
# $(DIST), and nothing else: no signing, no packages, no release. The Windows
# ones are made to take the DLLs they are linked with from System32 alone
# (app/src/system32.rs).
binaries: image
	rm -f $(addprefix $(DIST)/,$(BINARIES))
	$(IN_LINUX_DOCKER) python3 -I scripts/xkb/xkb.py build /out/xkb x86_64 aarch64
	$(IN_LINUX_DOCKER) python3 -I scripts/xkb/xkb.py check /out/xkb x86_64 aarch64
	$(IN_LINUX_DOCKER) cargo build --release -p floe
	$(IN_LINUX_DOCKER) cargo build --release -p floe --target aarch64-unknown-linux-gnu
	$(IN_DOCKER) cargo build --release -p floe --target x86_64-pc-windows-gnu
	$(IN_DOCKER) cargo build --release -p floe --target aarch64-pc-windows-gnullvm
	cp target/release-docker-linux/release/floe $(DIST)/floe-linux-x86_64
	cp target/release-docker-linux/aarch64-unknown-linux-gnu/release/floe $(DIST)/floe-linux-aarch64
	cp target/release-docker/x86_64-pc-windows-gnu/release/floe.exe $(DIST)/floe-windows-x86_64.exe
	cp target/release-docker/aarch64-pc-windows-gnullvm/release/floe.exe $(DIST)/floe-windows-aarch64.exe
	python3 -I scripts/release/system32.py $(WINDOWS_PROGRAMS)

# release builds the Linux and Windows programs (binaries), signs the Windows
# ones (sign-windows) with the certificate it built them to look for, makes
# the .deb and .rpm of each Linux one while CI builds the macOS ones for the
# tag, waits for that run and takes its two programs and two bundles, signs
# those (sign-macos), writes SHA256SUMS for all twelve files with the
# version line "# floe vX.Y.Z" first (a comment, so sha256sum -c and shasum -c
# read the file as before), signs it, and creates the release with everything
# at once. Nothing goes up unsigned.
release: release-check
	rm -f $(addprefix $(DIST)/,$(RELEASE_FILES) SHA256SUMS SHA256SUMS.sig floe-macos-aarch64.app.tar.gz floe-macos-x86_64.app.tar.gz)
	@signer=; \
	if [ -f "$(WINDOWS_SIGNING_KEY)" ] && [ -f "$(WINDOWS_SIGNING_CERT)" ]; then \
		signer=$$(openssl x509 -in "$(WINDOWS_SIGNING_CERT)" -noout -fingerprint -sha256 \
			| sed 's/.*=//; s/://g' | tr A-F a-f); \
		[ $${#signer} = 64 ] || { echo "cannot read $(WINDOWS_SIGNING_CERT)" >&2; exit 1; }; \
	fi; \
	$(MAKE) --no-print-directory binaries WINDOWS_SIGNER=$$signer || exit 1; \
	for p in $(WINDOWS_PROGRAMS); do \
		[ -z "$$signer" ] || grep -qaF "$$signer" "$$p" \
			|| { echo "$$p does not hold its input helper to the signature of $$signer" >&2; exit 1; }; \
	done
	$(MAKE) --no-print-directory sign-windows
	packaging/linux/build.sh $(VERSION) $(DIST)/floe-linux-x86_64 $(DIST) x86_64
	packaging/linux/build.sh $(VERSION) $(DIST)/floe-linux-aarch64 $(DIST) aarch64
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
		gh run download $$run -R $(REPO) -n floe-macos-$$arch.app -D $(DIST) || exit 1; \
	done
	$(MAKE) --no-print-directory sign-macos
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
	rm -f $(addprefix $(DIST)/,$(RELEASE_FILES) floe-linux-x86_64-static SHA256SUMS SHA256SUMS.sig floe-macos-aarch64.app.tar.gz floe-macos-x86_64.app.tar.gz)
