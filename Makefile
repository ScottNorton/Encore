# Harman Kardon Invoke Community Firmware — Top-level Makefile
#
# All build outputs go to build/ in the repo root.
#
# On Windows, Linux tasks route through WSL automatically.
# On Linux (native or CI), everything runs directly.

SHELL := bash

# Auto-detect OS: on Windows, route Linux commands through WSL.
# On Linux (native or CI), run directly.
IS_WINDOWS := $(shell uname -s 2>/dev/null | grep -qi mingw && echo 1 || (uname -s 2>/dev/null | grep -qi msys && echo 1 || echo 0))

ifeq ($(IS_WINDOWS),1)
  # Windows: delegate Linux tasks to WSL with login shell for PATH
  WSL := wsl.exe -d Ubuntu -u root -- bash -lc
  REPO_WIN := $(CURDIR)
  REPO_WSL = $(shell wsl.exe -d Ubuntu -- bash -c "wslpath '$(CURDIR)'" 2>/dev/null)
  RUN_LINUX = $(WSL) "cd '$(REPO_WSL)' && $(1)"
else
  # Linux (native, CI, WSL shell): run directly
  RUN_LINUX = bash -lc "cd '$(CURDIR)' && $(1)"
endif

.PHONY: help test test-spotify test-spotify-arm test-arm test-sendspin test-voice lint lint-app tls firmware wasm encore spotify-logos app-dist app-icons app app-dev app-android app-android-dev kernel kernel-vendor kexec download clean clean-kernel clean-kernel-vendor clean-kexec clean-all distclean verify check-wsl

# Default target — show usage
.DEFAULT_GOAL := help

# Verify WSL is available (Windows only — Linux skips this)
check-wsl:
ifeq ($(IS_WINDOWS),1)
	@if [ -z "$(REPO_WSL)" ]; then \
		echo "ERROR: Could not detect WSL path for $(REPO_WIN)"; \
		echo "  Ensure WSL Ubuntu is running: wsl -d Ubuntu echo ok"; \
		echo "  Or set REPO_WSL manually: make REPO_WSL=/mnt/c/path/to/HKInvoke firmware"; \
		exit 1; \
	fi
endif

help:
	@echo "Harman Kardon Invoke Community Firmware"
	@echo ""
	@echo "Targets:"
	@echo "  make encore           Build WASM dashboard + ARM binary (SKIP_SPOTIFY=1: without Spotify)"
	@echo "  make firmware         Build full firmware image"
	@echo "  make tls              Create the TLS fallback pair in build/tls/"
	@echo "  make wasm             Build WASM web dashboard only"
	@echo "  make test             Run Rust tests"
	@echo "  make test-spotify     Run the Spotify and firewall tests that need root (Linux)"
	@echo "  make test-spotify-arm Run them on emulated 32-bit ARM (Linux)"
	@echo "  make test-arm         Run the tests about numbers on emulated 32-bit ARM (Linux)"
	@echo "  make test-sendspin    Play to two speakers with Music Assistant's library"
	@echo "  make test-voice       Talk to a speaker with Home Assistant's libraries"
	@echo "  make lint             rustfmt --check + clippy gate"
	@echo "  make lint-app         Clippy gate for the desktop app"
	@echo "  make app              Build desktop app"
	@echo "  make app-dev          Run desktop app in dev mode"
	@echo "  make app-android      Build Android app"
	@echo "  make app-android-dev  Run Android app in dev mode"
	@echo "  make kernel           Build 6.1 kernel for kexec"
	@echo "  make kernel-vendor    Build vendor 3.8.13 kernel"
	@echo "  make kexec            Build kexec module + tools"
	@echo "  make download         Set up stock firmware image"
	@echo "  make verify           Check for credential leaks"
	@echo "  make clean            Remove build/ and Cargo artifacts"
	@echo "  make clean-all        Clean everything"
	@echo ""
	@echo "Workflow:  make download, make firmware, flash"
	@echo "Output:    build/encore, build/firmware/, build/desktop/, build/android/"

test:
	cd encore && cargo test --workspace --exclude encore-app

# Spotify's player gets a user and a folder of its own on the speaker. Testing that takes root,
# so these tests are separate. They use a stand-in for the player. Linux only.
test-spotify:
	cd encore && CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=sudo \
		cargo test -p encore-firmware -- --ignored --test-threads=1 spotify:: network::firewall::

# The same on 32-bit ARM, with the libraries that become part of Encore. Needs QEMU registered for
# ARM programs (Debian and Ubuntu: qemu-user, qemu-user-binfmt, gcc-arm-linux-gnueabihf).
ARM_GLIBC := armv7-unknown-linux-gnueabihf
ARM_MUSL := armv7-unknown-linux-musleabihf
test-spotify-arm: export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER := arm-linux-gnueabihf-gcc
test-spotify-arm: export QEMU_LD_PREFIX := /usr/arm-linux-gnueabihf
test-spotify-arm:
	python3 scripts/build/build_spotify_runtime.py
	cd encore && cargo test --target $(ARM_GLIBC) -p encore-audio-link -p encore-pulse
	cd encore && cargo build --target $(ARM_GLIBC) -p encore-firmware --example pretend_soloist
	cd encore && CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUNNER="sudo env \
			ENCORE_TEST_SOLOIST=$(CURDIR)/encore/target/$(ARM_GLIBC)/debug/examples/pretend_soloist \
			ENCORE_TEST_RUNTIME=$(CURDIR)/build/spotify-runtime/runtime.tar.gz" \
		cargo test --target $(ARM_MUSL) -p encore-firmware spotify::life -- --ignored --test-threads=1

# Numbers have 32 bits on the speaker, and some positions begin anew after half a day of sound.
# Needs QEMU, as above.
test-arm:
	cd encore && cargo test --target $(ARM_MUSL) -p encore-firmware -- \
		audio::mixer audio::resample odd_timestamps a_long_time sendspin::clock sendspin::noise

# Two pretend speakers and the library that Music Assistant is built on, which decides what is
# right. Needs Python 3.12 or newer, and installs the library in a folder of its own.
test-sendspin:
	python3 -m venv build/sendspin
	build/sendspin/bin/pip install --quiet "aiosendspin[server]==14.0.0"
	cd encore && PYTHON=$(CURDIR)/build/sendspin/bin/python \
		cargo test -p encore-firmware sendspin::tests::interop -- --ignored --nocapture

# The same for the voice assistant, with the library that Home Assistant talks to satellites with.
test-voice:
	python3 -m venv build/voice
	build/voice/bin/pip install --quiet "wyoming==1.11.0" "aioesphomeapi==46.34.0"
	cd encore && PYTHON=$(CURDIR)/build/voice/bin/python \
		cargo test -p encore-firmware interop_with_the_library -- --ignored --nocapture

# Format + lint gate: rustfmt --check first, then clippy. The -A lints are deferred
# refactors, not bugs. encore-app is excluded (Tauri needs system GTK/webkit). encore-wasm
# is linted on its wasm32 target and kept warning-clean on purpose: nightly-2025-12-07's
# diagnostic renderer ICEs while drawing wasm warning spans, so any new wasm warning
# surfaces as a clippy ICE — keeping it at zero means there is nothing to render and no ICE.
lint:
	cd encore && cargo fmt --all --check
	cd encore && cargo clippy --workspace --exclude encore-app --exclude encore-wasm --all-targets -- \
		-D warnings \
		-A clippy::too_many_arguments -A clippy::type_complexity -A clippy::large_enum_variant \
		-A clippy::needless_range_loop -A clippy::manual_async_fn -A clippy::wrong_self_convention
	cd encore && cargo clippy -p encore-wasm --target wasm32-unknown-unknown --all-targets -- \
		-D warnings \
		-A clippy::too_many_arguments -A clippy::type_complexity -A clippy::needless_range_loop

# SSH password test with real mounts. Linux only. It gets root and a mount namespace of its
# own, so this computer's files stay as they are.
.PHONY: test-ssh
test-ssh:
	cd encore && CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="sudo unshare --mount --propagation private" \
		cargo test -p encore-firmware ssh:: -- --ignored --test-threads=1

# Clippy gate for the desktop app, kept out of `lint` because it needs Tauri's system
# packages (WebKitGTK and friends on Linux). The app embeds build/app-dist when it
# compiles, so run `make app-dist` first; CI uses a placeholder page instead.
lint-app:
	cd encore && cargo clippy -p encore-app --all-targets -- -D warnings

firmware: encore check-wsl
	$(call RUN_LINUX,bash scripts/build/build_firmware.sh)

# TLS fallback pair for the firmware image (git-ignored). `make firmware` runs
# this too; run it by hand to inspect or replace the files first.
tls:
	bash scripts/build/gen_tls_fallback.sh

wasm:
	wasm-pack build encore/crates/encore-wasm --target web --out-dir ../../web/pkg

encore: wasm
	bash scripts/build/build_encore.sh

# The dashboard shows Spotify's logo, as Spotify requires. The files are Spotify's, so they aren't in
# this repository and have to be fetched. `make encore` does that by itself.
spotify-logos:
	python3 -c '' 2>/dev/null && P=python3 || P=python; $$P scripts/build/fetch_spotify_logos.py

# Assemble web dashboard + branding into build/app-dist/ for Tauri
app-dist: wasm spotify-logos
	@echo "=== Assembling app-dist ==="
	rm -rf build/app-dist
	mkdir -p build/app-dist/branding
	cp -r encore/web/* build/app-dist/
	cp branding/*.png build/app-dist/branding/

app-icons:
	@echo "=== Generating Tauri app icons ==="
	cd encore/crates/encore-app && cargo tauri icon ../../../branding/app-icon-dark.png

app: app-dist app-icons
	@# Clear WebView2 cache to prevent stale frontend content. Other programs use WebView2
	@# too, so stop only the processes whose command line names Encore's data folder.
	-powershell.exe -NoProfile -Command "Get-CimInstance Win32_Process | Where-Object { \$$_.Name -eq 'msedgewebview2.exe' -and \$$_.CommandLine -like '*\com.encore.speaker\*' } | ForEach-Object { Stop-Process -Id \$$_.ProcessId -Force }" 2>/dev/null; true
	rm -rf "$(LOCALAPPDATA)/com.encore.speaker" 2>/dev/null; true
	cd encore/crates/encore-app && cargo tauri build
	@echo "=== Collecting desktop build outputs ==="
	mkdir -p build/desktop
	cp -f encore/target/release/bundle/msi/*.msi build/desktop/ 2>/dev/null; true
	cp -f encore/target/release/bundle/nsis/*-setup.exe build/desktop/ 2>/dev/null; true
	cp -f encore/target/release/bundle/dmg/*.dmg build/desktop/ 2>/dev/null; true
	cp -f encore/target/release/bundle/deb/*.deb build/desktop/ 2>/dev/null; true
	cp -f encore/target/release/bundle/appimage/*.AppImage build/desktop/ 2>/dev/null; true
	@echo "  Output: build/desktop/"
	@ls -lh build/desktop/

app-dev: app-dist app-icons
	cd encore/crates/encore-app && cargo tauri dev

ANDROID_BUILD_TOOLS = $(shell ls -d "$(LOCALAPPDATA)/Android/Sdk/build-tools"/*/ 2>/dev/null | tail -1)

app-android: app-dist app-icons
	cd encore/crates/encore-app && cargo tauri android build
	@echo "=== Signing and collecting Android build ==="
	mkdir -p build/android
	@if [ ! -f build/encore-debug.keystore ]; then \
		echo "  Generating debug keystore..."; \
		keytool -genkeypair \
			-keystore "$(CURDIR)\build\encore-debug.keystore" \
			-alias encore -keyalg RSA -keysize 2048 -validity 10000 \
			-storepass encore123 -keypass encore123 \
			-dname "CN=Encore Debug, O=Encore, C=US" 2>/dev/null; \
	fi
	"$(ANDROID_BUILD_TOOLS)zipalign.exe" -f 4 \
		"$(CURDIR)\encore\crates\encore-app\gen\android\app\build\outputs\apk\universal\release\app-universal-release-unsigned.apk" \
		"$(CURDIR)\build\android\app-aligned.apk"
	"$(ANDROID_BUILD_TOOLS)apksigner.bat" sign \
		--ks "$(CURDIR)\build\encore-debug.keystore" \
		--ks-key-alias encore --ks-pass pass:encore123 --key-pass pass:encore123 \
		--out "$(CURDIR)\build\android\Encore.apk" \
		"$(CURDIR)\build\android\app-aligned.apk"
	rm -f build/android/app-aligned.apk
	cp -f encore/crates/encore-app/gen/android/app/build/outputs/bundle/universalRelease/*.aab build/android/ 2>/dev/null; true
	@echo "  Output: build/android/"
	@ls -lh build/android/

app-android-dev: app-dist app-icons
	cd encore/crates/encore-app && cargo tauri android dev

kernel: check-wsl
	$(call RUN_LINUX,bash scripts/build/build_kernel.sh)

kernel-vendor: check-wsl
	$(call RUN_LINUX,bash scripts/build/build_kernel_vendor.sh)

kexec: check-wsl
	$(call RUN_LINUX,bash scripts/build/build_kexec.sh)

download: check-wsl
	$(call RUN_LINUX,bash scripts/build/download_firmware.sh)

clean:
	rm -rf build
	cd encore && cargo clean 2>/dev/null; true
	rm -rf encore/web/pkg

clean-kernel: check-wsl
	$(call RUN_LINUX,bash scripts/build/build_kernel.sh clean)

clean-kernel-vendor: check-wsl
	$(call RUN_LINUX,bash scripts/build/build_kernel_vendor.sh clean)

clean-kexec: check-wsl
	$(call RUN_LINUX,bash scripts/build/build_kexec.sh clean)

clean-all: clean clean-kernel clean-kernel-vendor clean-kexec

distclean: clean-all
	@echo "=== Removing build directory ==="
	$(call RUN_LINUX,rm -rf ~/hkinvoke-build)
	@echo "Done"

verify:
	bash scripts/verify.sh $(VERIFY_ARGS)
