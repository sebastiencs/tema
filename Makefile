CARGO ?= cargo
PROFILE ?= dist
TARGET_SUBDIR := $(if $(filter dev,$(PROFILE)),debug,$(PROFILE))
TARGET_DIR ?= $(CURDIR)/target/$(TARGET_SUBDIR)

PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
LIBEXECDIR ?= $(PREFIX)/libexec
DATADIR ?= $(PREFIX)/share
SYSTEMD_USER_DIR ?= $(PREFIX)/lib/systemd/user
DESTDIR ?=

XDG_DATA_HOME ?= $(HOME)/.local/share
XDG_CONFIG_HOME ?= $(HOME)/.config
USER_BINDIR ?= $(HOME)/.local/bin
USER_PORTAL_DIR ?= $(XDG_DATA_HOME)/xdg-desktop-portal/portals
USER_PORTAL_CONF_DIR ?= $(XDG_CONFIG_HOME)/xdg-desktop-portal
USER_DBUS_SERVICE_DIR ?= $(XDG_DATA_HOME)/dbus-1/services
USER_SYSTEMD_DIR ?= $(XDG_CONFIG_HOME)/systemd/user

BINS := \
	tema \
	temactl \
	tema-shell \
	tema-settings \
	tema-lock \
	tema-greeter \
	tema-annotate \
	tema-monitor \
	pinentry-tema

PORTAL_BIN := xdg-desktop-portal-tema
ALL_BINS := $(BINS) $(PORTAL_BIN)

PORTAL_DATA_DIR := $(CURDIR)/data/portal
SESSION_FILE := $(CURDIR)/data/tema.desktop
SESSION_LAUNCHER := $(CURDIR)/data/tema-session
SESSION_SERVICE := $(CURDIR)/data/tema.service
SHELL_SERVICE := $(CURDIR)/data/tema-shell.service

ifeq ($(PROFILE),release)
CARGO_PROFILE_FLAG := --release
else ifeq ($(PROFILE),dev)
CARGO_PROFILE_FLAG :=
else ifeq ($(PROFILE),debug)
CARGO_PROFILE_FLAG :=
else
CARGO_PROFILE_FLAG := --profile $(PROFILE)
endif

.DEFAULT_GOAL := help
.PHONY: help build build-portal link-user install-user uninstall-user install uninstall

help:
	@printf "Tema Makefile targets:\n"
	@printf "  make build            Build all workspace binaries (PROFILE=%s)\n" "$(PROFILE)"
	@printf "  make build-portal     Build only %s (PROFILE=%s)\n" "$(PORTAL_BIN)" "$(PROFILE)"
	@printf "  make link-user        Symlink binaries & portal configs to repo into %s\n" "$(HOME)/.local"
	@printf "  make install-user     Copy binaries & portal configs into %s\n" "$(HOME)/.local"
	@printf "  make uninstall-user   Remove user-local binaries/symlinks & portal configs\n"
	@printf "  make install          Install system-wide (PREFIX=%s DESTDIR=%s)\n" "$(PREFIX)" "$(DESTDIR)"
	@printf "  make uninstall        Remove system-wide installation\n"
	@printf "  Profiles: dist (default, thin-LTO production), release (fast dev), dev\n"

build:
	$(CARGO) build --workspace $(CARGO_PROFILE_FLAG)

build-portal:
	$(CARGO) build -p tema-shell --bin $(PORTAL_BIN) $(CARGO_PROFILE_FLAG)

link-user:
	install -d "$(USER_BINDIR)" "$(USER_PORTAL_DIR)" "$(USER_PORTAL_CONF_DIR)" \
		"$(USER_DBUS_SERVICE_DIR)" "$(USER_SYSTEMD_DIR)"
	@for bin in $(ALL_BINS); do \
		ln -sfn "$(TARGET_DIR)/$$bin" "$(USER_BINDIR)/$$bin"; \
	done
	ln -sfn "$(PORTAL_DATA_DIR)/tema.portal" "$(USER_PORTAL_DIR)/tema.portal"
	ln -sfn "$(PORTAL_DATA_DIR)/tema-portals.conf" "$(USER_PORTAL_CONF_DIR)/tema-portals.conf"
	sed "s|/usr/libexec/$(PORTAL_BIN)|$(USER_BINDIR)/$(PORTAL_BIN)|g" \
		"$(PORTAL_DATA_DIR)/org.freedesktop.impl.portal.desktop.tema.service" \
		> "$(USER_DBUS_SERVICE_DIR)/org.freedesktop.impl.portal.desktop.tema.service"
	sed "s|/usr/libexec/$(PORTAL_BIN)|$(USER_BINDIR)/$(PORTAL_BIN)|g" \
		"$(PORTAL_DATA_DIR)/xdg-desktop-portal-tema.service" \
		> "$(USER_SYSTEMD_DIR)/xdg-desktop-portal-tema.service"
	sed "s|/usr/local/bin/tema-shell|$(USER_BINDIR)/tema-shell|g" \
		"$(SHELL_SERVICE)" \
		> "$(USER_SYSTEMD_DIR)/tema-shell.service"
	-systemctl --user daemon-reload 2>/dev/null || true

install-user:
	install -d "$(USER_BINDIR)" "$(USER_PORTAL_DIR)" "$(USER_PORTAL_CONF_DIR)" \
		"$(USER_DBUS_SERVICE_DIR)" "$(USER_SYSTEMD_DIR)"
	@for bin in $(ALL_BINS); do \
		install -m 755 "$(TARGET_DIR)/$$bin" "$(USER_BINDIR)/$$bin"; \
	done
	install -m 644 "$(PORTAL_DATA_DIR)/tema.portal" "$(USER_PORTAL_DIR)/tema.portal"
	install -m 644 "$(PORTAL_DATA_DIR)/tema-portals.conf" "$(USER_PORTAL_CONF_DIR)/tema-portals.conf"
	sed "s|/usr/libexec/$(PORTAL_BIN)|$(USER_BINDIR)/$(PORTAL_BIN)|g" \
		"$(PORTAL_DATA_DIR)/org.freedesktop.impl.portal.desktop.tema.service" \
		> "$(USER_DBUS_SERVICE_DIR)/org.freedesktop.impl.portal.desktop.tema.service"
	sed "s|/usr/libexec/$(PORTAL_BIN)|$(USER_BINDIR)/$(PORTAL_BIN)|g" \
		"$(PORTAL_DATA_DIR)/xdg-desktop-portal-tema.service" \
		> "$(USER_SYSTEMD_DIR)/xdg-desktop-portal-tema.service"
	sed "s|/usr/local/bin/tema-shell|$(USER_BINDIR)/tema-shell|g" \
		"$(SHELL_SERVICE)" \
		> "$(USER_SYSTEMD_DIR)/tema-shell.service"
	chmod 644 \
		"$(USER_DBUS_SERVICE_DIR)/org.freedesktop.impl.portal.desktop.tema.service" \
		"$(USER_SYSTEMD_DIR)/tema-shell.service" \
		"$(USER_SYSTEMD_DIR)/xdg-desktop-portal-tema.service"
	-systemctl --user daemon-reload 2>/dev/null || true

uninstall-user:
	@for bin in $(ALL_BINS); do \
		rm -f "$(USER_BINDIR)/$$bin"; \
	done
	rm -f \
		"$(USER_PORTAL_DIR)/tema.portal" \
		"$(USER_PORTAL_CONF_DIR)/tema-portals.conf" \
		"$(USER_DBUS_SERVICE_DIR)/org.freedesktop.impl.portal.desktop.tema.service" \
		"$(USER_SYSTEMD_DIR)/tema-shell.service" \
		"$(USER_SYSTEMD_DIR)/xdg-desktop-portal-tema.service"
	-systemctl --user daemon-reload 2>/dev/null || true

install:
	install -d \
		"$(DESTDIR)$(BINDIR)" \
		"$(DESTDIR)$(LIBEXECDIR)" \
		"$(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals" \
		"$(DESTDIR)$(DATADIR)/xdg-desktop-portal" \
		"$(DESTDIR)$(DATADIR)/dbus-1/services" \
		"$(DESTDIR)$(DATADIR)/wayland-sessions" \
		"$(DESTDIR)$(SYSTEMD_USER_DIR)"
	@for bin in $(BINS); do \
		install -m 755 "$(TARGET_DIR)/$$bin" "$(DESTDIR)$(BINDIR)/$$bin"; \
	done
	install -m 755 "$(SESSION_LAUNCHER)" "$(DESTDIR)$(BINDIR)/tema-session"
	install -m 755 "$(TARGET_DIR)/$(PORTAL_BIN)" "$(DESTDIR)$(LIBEXECDIR)/$(PORTAL_BIN)"
	install -m 644 "$(PORTAL_DATA_DIR)/tema.portal" \
		"$(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/tema.portal"
	install -m 644 "$(PORTAL_DATA_DIR)/tema-portals.conf" \
		"$(DESTDIR)$(DATADIR)/xdg-desktop-portal/tema-portals.conf"
	sed "s|/usr/libexec/$(PORTAL_BIN)|$(LIBEXECDIR)/$(PORTAL_BIN)|g" \
		"$(PORTAL_DATA_DIR)/org.freedesktop.impl.portal.desktop.tema.service" \
		> "$(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.impl.portal.desktop.tema.service"
	sed "s|/usr/libexec/$(PORTAL_BIN)|$(LIBEXECDIR)/$(PORTAL_BIN)|g" \
		"$(PORTAL_DATA_DIR)/xdg-desktop-portal-tema.service" \
		> "$(DESTDIR)$(SYSTEMD_USER_DIR)/xdg-desktop-portal-tema.service"
	sed "s|/usr/local/bin/tema|$(BINDIR)/tema|g" \
		"$(SESSION_SERVICE)" \
		> "$(DESTDIR)$(SYSTEMD_USER_DIR)/tema.service"
	sed "s|/usr/local/bin/tema-shell|$(BINDIR)/tema-shell|g" \
		"$(SHELL_SERVICE)" \
		> "$(DESTDIR)$(SYSTEMD_USER_DIR)/tema-shell.service"
	sed "s|/usr/local/bin/tema-session|$(BINDIR)/tema-session|g" \
		"$(SESSION_FILE)" \
		> "$(DESTDIR)$(DATADIR)/wayland-sessions/tema.desktop"
	chmod 644 \
		"$(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.impl.portal.desktop.tema.service" \
		"$(DESTDIR)$(DATADIR)/wayland-sessions/tema.desktop" \
		"$(DESTDIR)$(SYSTEMD_USER_DIR)/tema.service" \
		"$(DESTDIR)$(SYSTEMD_USER_DIR)/tema-shell.service" \
		"$(DESTDIR)$(SYSTEMD_USER_DIR)/xdg-desktop-portal-tema.service"

uninstall:
	@for bin in $(BINS); do \
		rm -f "$(DESTDIR)$(BINDIR)/$$bin"; \
	done
	rm -f \
		"$(DESTDIR)$(BINDIR)/tema-session" \
		"$(DESTDIR)$(LIBEXECDIR)/$(PORTAL_BIN)" \
		"$(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/tema.portal" \
		"$(DESTDIR)$(DATADIR)/xdg-desktop-portal/tema-portals.conf" \
		"$(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.impl.portal.desktop.tema.service" \
		"$(DESTDIR)$(DATADIR)/wayland-sessions/tema.desktop" \
		"$(DESTDIR)$(SYSTEMD_USER_DIR)/tema.service" \
		"$(DESTDIR)$(SYSTEMD_USER_DIR)/tema-shell.service" \
		"$(DESTDIR)$(SYSTEMD_USER_DIR)/xdg-desktop-portal-tema.service"
