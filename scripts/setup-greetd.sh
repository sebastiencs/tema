#!/bin/sh
set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "Run with sudo: sudo ./scripts/setup-greetd.sh" >&2
    exit 1
fi

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
REPO_DIR="$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)"
TARGET_USER="${SUDO_USER:-sebastien}"
TARGET_HOME="$(getent passwd "$TARGET_USER" | cut -d: -f6)"

if [ -z "$TARGET_HOME" ] || [ ! -d "$TARGET_HOME" ]; then
    echo "Could not resolve home directory for user '$TARGET_USER'" >&2
    exit 1
fi

# Preflight: verify all 10 release binaries and bspwm-session exist before changing system files.
ALL_BINS="tema temactl tema-shell tema-settings tema-lock tema-greeter tema-annotate tema-monitor pinentry-tema xdg-desktop-portal-tema"
for bin in $ALL_BINS; do
    if [ ! -x "$REPO_DIR/target/release/$bin" ]; then
        echo "Missing release binary: $REPO_DIR/target/release/$bin" >&2
        echo "Run 'make build' first." >&2
        exit 1
    fi
done

BSPWM_SESSION_SRC="$TARGET_HOME/.local/bin/bspwm-session"
if [ ! -x "$BSPWM_SESSION_SRC" ]; then
    echo "Missing executable: $BSPWM_SESSION_SRC" >&2
    exit 1
fi

echo "==> 1/6 Ensuring greetd and tuigreet are installed..."
rpm -q greetd tuigreet >/dev/null 2>&1 || dnf install -y greetd tuigreet

echo "==> 2/6 Installing Tema binaries, portals, and Wayland session under /usr/local..."
make -C "$REPO_DIR" install

echo "==> 3/6 Installing /usr/local/bin/bspwm-session and /usr/local/share/xsessions/bspwm.desktop..."
install -d /usr/local/share/xsessions
install -m 755 "$BSPWM_SESSION_SRC" /usr/local/bin/bspwm-session
cat > /usr/local/share/xsessions/bspwm.desktop <<'EOF'
[Desktop Entry]
Name=bspwm
Comment=Binary Space Partitioning Window Manager
Exec=/usr/local/bin/bspwm-session
Type=Application
DesktopNames=bspwm
EOF
chmod 644 /usr/local/share/xsessions/bspwm.desktop

echo "==> 4/6 Writing /etc/greetd/config.toml..."
if [ -f /etc/greetd/config.toml ] && [ ! -f /etc/greetd/config.toml.bak ]; then
    cp -a /etc/greetd/config.toml /etc/greetd/config.toml.bak
fi
cat > /etc/greetd/config.toml <<'EOF'
[terminal]
vt = 1

[default_session]
command = "tuigreet --time --remember --remember-session --sessions /usr/local/share/wayland-sessions:/usr/share/wayland-sessions --xsessions /usr/local/share/xsessions --no-xsession-wrapper --cmd '/usr/local/bin/tema-session'"
user = "greetd"
EOF
chmod 644 /etc/greetd/config.toml

echo "==> 5/6 Restoring SELinux labels..."
if command -v restorecon >/dev/null 2>&1; then
    restorecon -RF \
        /usr/local/bin \
        /usr/local/libexec \
        /usr/local/lib/systemd/user \
        /usr/local/share/dbus-1/services \
        /usr/local/share/xdg-desktop-portal \
        /usr/local/share/wayland-sessions \
        /usr/local/share/xsessions \
        /etc/greetd
fi

echo "==> 6/6 Configuring systemd services..."
systemctl disable gdm.service 2>/dev/null || true
systemctl enable --force greetd.service
systemctl enable getty@tty2.service
systemctl set-default graphical.target

echo ""
echo "Done! Installed:"
echo "  - Tema binaries & portals under /usr/local/"
echo "  - /usr/local/bin/tema-session & /usr/local/lib/systemd/user/tema.service"
echo "  - /usr/local/share/wayland-sessions/tema.desktop"
echo "  - /usr/local/bin/bspwm-session & /usr/local/share/xsessions/bspwm.desktop"
echo "  - /etc/greetd/config.toml (backup at /etc/greetd/config.toml.bak if one existed)"
echo "  - greetd.service enabled on VT1, getty@tty2.service enabled, default target = graphical.target"
echo ""
echo "Reboot (or run 'sudo systemctl isolate graphical.target' from a TTY) to enter greetd."
