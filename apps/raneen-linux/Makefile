# Raneen for Linux — the GTK shell around the Rust core (docs/DECISIONS.md AD-24).
#
#   make            build the core and the shell (release)
#   make run        run it from the build tree, logs in this terminal
#   make preview    the window with sample content and no side effects
#   make install    install for this user under ~/.local (no sudo)
#   make uninstall
#   make check      fmt + clippy + tests for the shell
#   make deb        the release package: build/raneen_<version>-1_<arch>.deb
#
# **Why `install` exists at all, for a binary that runs from the tree.** The
# GlobalShortcuts and RemoteDesktop portals identify an unsandboxed app by its
# application id, and match it to an installed `.desktop` file of that name.
# Without one, GNOME's permission dialogs have no app name to show, and some
# portal versions refuse the request outright. `make run` works for
# everything else; the shortcut is the part that wants installing.
#
# The core is the repository's own release build. On x86_64 that is tuned to
# nothing in particular (`.cargo/config.toml` sets GGML_NATIVE=OFF) and runs on
# the machine that built it — fine for you, not yet a release: AD-24 explains
# the per-ISA-level binaries a release needs.

ROOT       := $(abspath ../..)
CORE_DIR   := $(ROOT)/crates/raneen-core
CORE_BIN   := $(CORE_DIR)/target/release/raneen-core
SHELL_BIN  := target/release/raneen
APP_ID     := com.nexuscraftlabs.Raneen

PREFIX     ?= $(HOME)/.local
BINDIR     := $(PREFIX)/bin
LIBDIR     := $(PREFIX)/lib/raneen
APPDIR     := $(PREFIX)/share/applications
ICONDIR    := $(PREFIX)/share/icons/hicolor
EXT_UUID   := raneen-indicator@nexuscraftlabs.com
EXT_SRC    := gnome-extension/$(EXT_UUID)
EXTDIR     := $(HOME)/.local/share/gnome-shell/extensions/$(EXT_UUID)
PKG_EXTDIR := /usr/share/gnome-shell/extensions/$(EXT_UUID)
EXT_FILES  := metadata.json extension.js stylesheet.css raneen-symbolic.svg

.PHONY: all core shell run preview install extension uninstall check deb clean

all: core shell

core:
	cargo build --release --manifest-path $(CORE_DIR)/Cargo.toml

shell:
	cargo build --release

run: all
	$(SHELL_BIN)

preview: shell
	$(SHELL_BIN) --demo --no-core --no-portals

install: all
	install -Dm755 $(SHELL_BIN) $(BINDIR)/raneen
	install -Dm755 $(CORE_BIN) $(LIBDIR)/raneen-core
	install -Dm644 data/$(APP_ID).desktop $(APPDIR)/$(APP_ID).desktop
	sed -i 's|^Exec=raneen$$|Exec=$(BINDIR)/raneen|' $(APPDIR)/$(APP_ID).desktop
	install -Dm644 data/icons/$(APP_ID).svg $(ICONDIR)/scalable/apps/$(APP_ID).svg
	install -Dm644 data/icons/$(APP_ID)-symbolic.svg $(ICONDIR)/symbolic/apps/$(APP_ID)-symbolic.svg
	-update-desktop-database $(APPDIR) 2>/dev/null
	-gtk4-update-icon-cache -q -t -f $(ICONDIR) 2>/dev/null
	@$(MAKE) --no-print-directory extension
	@echo "Installed. Launch Raneen from your app grid, or run: $(BINDIR)/raneen"

# The floating pill (src/indicator.rs says why it has to be an extension).
# Enabled through the shell when it already knows the extension; otherwise
# added to `enabled-extensions`, because GNOME on Wayland only discovers new
# extensions at login — the first install needs one log out and in.
#
# When the .deb already ships this exact extension, do not *create* a user
# copy: one with the same uuid makes GNOME Shell switch to it mid-session, and
# that half-reload left the pill drawn with no stylesheet (a transparent
# background) until the next login. Never delete an existing user copy here
# either: the running shell may be loaded from it, and pulling its files out
# from under it takes the stylesheet away until the next login — which is what
# the first version of this rule did. A copy that differs from the package's
# (you are working on the extension) is installed as before.
extension:
	@command -v gnome-shell >/dev/null || { echo "No GNOME Shell; skipping the indicator extension."; exit 0; }; \
	if [ ! -d $(EXTDIR) ] && [ -d $(PKG_EXTDIR) ] && diff -rq $(EXT_SRC) $(PKG_EXTDIR) >/dev/null 2>&1; then \
	  echo "Indicator extension: using the installed package's identical copy."; \
	  exit 0; \
	fi; \
	for f in $(EXT_FILES); do install -Dm644 $(EXT_SRC)/$$f $(EXTDIR)/$$f; done; \
	if gnome-extensions enable $(EXT_UUID) 2>/dev/null; then \
	  echo "Indicator extension updated and enabled."; \
	else \
	  python3 scripts/enable-extension.py $(EXT_UUID) && \
	  echo "Indicator extension installed. Log out and back in once for GNOME to load it."; \
	fi; \
	if [ "$$(gsettings get org.gnome.shell disable-user-extensions 2>/dev/null)" = "true" ]; then \
	  echo "Note: all extensions are switched off on this desktop. Turn on 'Use Extensions' in the Extensions app, or press Turn on in Raneen › Dictation."; \
	fi; \
	echo "GNOME keeps an extension's old code until you log out, so log out and back in after updating it."

uninstall:
	rm -f $(BINDIR)/raneen $(LIBDIR)/raneen-core
	-rmdir $(LIBDIR) 2>/dev/null
	rm -f $(APPDIR)/$(APP_ID).desktop
	rm -f $(ICONDIR)/scalable/apps/$(APP_ID).svg $(ICONDIR)/symbolic/apps/$(APP_ID)-symbolic.svg
	@# Enabling is tracked by uuid, not by copy: disabling here would also
	@# switch off the copy the .deb installed. Only disable when this user
	@# copy is the only one.
	@if [ ! -d /usr/share/gnome-shell/extensions/$(EXT_UUID) ]; then \
	  gnome-extensions disable $(EXT_UUID) 2>/dev/null || true; \
	else \
	  echo "Keeping the indicator extension enabled: the installed package provides it."; \
	fi
	rm -f $(addprefix $(EXTDIR)/,$(EXT_FILES))
	-rmdir $(EXTDIR) 2>/dev/null

# Builds the core once per x86-64 level and checks each one's instructions;
# see the script's header. Takes a while the first time.
deb:
	scripts/build-deb.sh

check:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo test

clean:
	cargo clean
