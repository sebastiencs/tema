# Tema `greetd` + Dual-Session (`Tema` ↔ `bspwm`) Migration Plan

Make `tema` the default desktop session via `greetd` + `tuigreet` on VT1 while keeping the user's full existing `bspwm` + `systemd --user` stack (`user.target` / `bspwm.target` / `xorg.target`) cleanly toggleable on demand, without `xorg.service` colliding with `tema`'s Xwayland `:0` socket, `config.fish` hijacking VT1, or stale env/services leaking across `Tema` ↔ `bspwm` switches.

## Prerequisites
- `wip` branch at `747d735` (note: `Makefile` is currently untracked in the working tree; Phase 1 updates and commits `Makefile` + `data/tema.desktop` directly on `wip` once approved, or after committing `Makefile` first if using a worktree).
- `greetd` and `tuigreet` are already installed on Fedora 45 (`greetd-0.10.3-12.fc45`, `tuigreet-0.9.1-8.fc45`, greeter user `greetd`).
- `sudo` requires an interactive password (`SUDO_NOPASS=no`), so Phase 3 stages and validates the audited root setup script `scripts/setup-greetd.sh` for the user to run with `sudo`.

## Read first
- `Makefile` (`BINS`, `PORTAL_BIN`, `install`, `uninstall`, `PREFIX`, `DATADIR`, `BINDIR`)
- `data/portal/` (`tema.portal`, `tema-portals.conf`, `org.freedesktop.impl.portal.desktop.tema.service`, `xdg-desktop-portal-tema.service`)
- `/home/sebastien/.config/fish/config.fish` (`L1–12`)
- `/home/sebastien/.config/systemd/user/{default.target,user.target,bspwm.target,xorg.target,xorg.service,bspwm.service}`

## What it is, and what it is not
- **In scope:**
  - Adding `data/tema.desktop` and wiring `wayland-sessions/tema.desktop` into `Makefile` (`install` / `uninstall`).
  - Decoupling `~/.config/systemd/user/default.target` from `user.target` (`bspwm.target`) so `xorg.service` does not fire when `tema` starts Xwayland `:0`, while preserving all WM-agnostic services (`default.target.wants/`: `oo7-daemon`, `emacs-tema`, `taildrop`, `adb`; `sockets.target.wants/`: `gpg-agent.socket`, `gpg-agent-ssh.socket`; `timers.target.wants/`: `antigravity-updater.timer`).
  - Removing stale `~/.local/bin/tema-shell` and `~/.local/bin/tema-settings` symlinks that currently shadow `/usr/local/bin/`.
  - Disabling the VT1 `exec /usr/bin/Xorg :0 vt1` hook in `~/.config/fish/config.fish`.
  - Creating `~/.local/bin/bspwm-session` (with clean `bspc quit` detection, explicit stop of all X11/bspwm user services, and Wayland/D-Bus env cleanup) + `/usr/local/share/xsessions/bspwm.desktop`.
  - Staging a verified root setup script `scripts/setup-greetd.sh` (`greetd` + `tuigreet` on VT1 using `user = "greetd"`, `--sessions` for Wayland + `--xsessions /usr/local/share/xsessions --no-xsession-wrapper` for `bspwm`, `make install`, SELinux `restorecon -RF`, `systemctl enable --force greetd.service`, `getty@tty2.service`, `graphical.target`).
- **Out of scope:**
  - Adding `--greeter` / exit-on-child-exit mode to `tema` for `tema-greeter` (deferred until after `greetd` + `tuigreet` is verified in daily use).
  - Re-enabling `kmscon` on VT1 (VT1 belongs to `greetd`; `kmscon` can be enabled on VT3+ separately if desired).
  - Modifying `~/.config/bspwm/bspwmrc` or the unit files inside `user.target.wants/`.

## Decisions this plan relies on
| ID | Summary |
|---|---|
| D1 | Use `greetd` + `tuigreet` on VT1 (`user = "greetd"`, `--remember --remember-session --cmd /usr/local/bin/tema`) so the login screen never breaks while actively hacking on `tema`, while giving 1-key `Tema` ↔ `bspwm` switching. |
| D2 | Install system-wide under `PREFIX=/usr/local` via `Makefile` (copying binaries rather than symlinking into `/home`, and removing stale `~/.local/bin/tema-*` symlinks) + run SELinux `restorecon -RF` so `greetd` / system services never hit `user_home_t` denials and `cargo build --release` never overwrites a live session. |
| D3 | Pass Wayland session dirs to `tuigreet --sessions /usr/local/share/wayland-sessions:/usr/share/wayland-sessions` and X11 session dir to `--xsessions /usr/local/share/xsessions --no-xsession-wrapper` so `bspwm-session` owns `Xorg` cleanly without double-launching `startx` or misclassifying X11 as Wayland. |
| D4 | Keep `user.target` (`bspwm.target` / `xorg.target` / `user.target.wants/*`) untouched; remove `default.target -> user.target`, start `user.target` from `bspwm-session`, exit cleanly when `bspwm.service` stops (`bspc quit`), and explicitly stop all X11/bspwm user services in `cleanup()`. |

## Versions
No new Cargo dependencies. System packages: `greetd` (`0.10.3-12.fc45`), `tuigreet` (`0.9.1-8.fc45`) from Fedora repos.

## Phase Dependency Graph
```
Phase 1 (Repo: data/tema.desktop + Makefile)  ──┐
                                                 ├──> Phase 3 (Stage scripts/setup-greetd.sh & verify)
Phase 2 (User config: systemd + fish + bspwm) ──┘
```
- **Phase 1** (repo files only) and **Phase 2** (user dotfiles only) touch completely disjoint files and can run in parallel.
- **Phase 3** depends on Phase 1 (`Makefile` `install` target) and Phase 2 (`~/.local/bin/bspwm-session`).

---

## Phase 1: Add `data/tema.desktop` and wire into `Makefile`

**Goal:** Add the Wayland session desktop file `data/tema.desktop` and update `Makefile` so `make install` / `make uninstall` manage `$(DATADIR)/wayland-sessions/tema.desktop` alongside all binaries and portal files.

**Edit:**
- `data/tema.desktop` (new)
- `Makefile` (currently untracked on `wip`; stage and commit alongside `data/tema.desktop`)

### Contracts
`data/tema.desktop`:
```ini
[Desktop Entry]
Name=Tema
Comment=Tema Wayland Compositor
Exec=/usr/local/bin/tema
Type=Application
DesktopNames=tema
```

### Steps
1. Create `data/tema.desktop` with the exact contents above.
2. In `Makefile`:
   - Add `SESSION_FILE := $(CURDIR)/data/tema.desktop`.
   - In `install`:
     - Add `"$(DESTDIR)$(DATADIR)/wayland-sessions"` to the `install -d` directory list.
     - Rewrite `Exec=/usr/local/bin/tema` to `Exec=$(BINDIR)/tema` via `sed` into `"$(DESTDIR)$(DATADIR)/wayland-sessions/tema.desktop"` and `chmod 644`.
   - In `uninstall`:
     - Remove `"$(DESTDIR)$(DATADIR)/wayland-sessions/tema.desktop"`.
3. Verify with a non-root `DESTDIR` dry-run (`make install DESTDIR=/tmp/tema-make-check`, assert all files + `Exec=/usr/local/bin/tema`, `make uninstall DESTDIR=/tmp/tema-make-check`, assert cleanup, `rm -rf /tmp/tema-make-check`).

### Tests
- Non-root `DESTDIR` install/uninstall smoke test verifying:
  - All 9 `BINS` installed to `$DESTDIR/usr/local/bin/` with mode `755`
  - `xdg-desktop-portal-tema` installed to `$DESTDIR/usr/local/libexec/` with mode `755`
  - All 4 portal files installed under `$DESTDIR/usr/local/share/` and `$DESTDIR/usr/local/lib/systemd/user/`
  - `tema.desktop` installed to `$DESTDIR/usr/local/share/wayland-sessions/tema.desktop` with `Exec=/usr/local/bin/tema`
  - `make uninstall DESTDIR=...` removes every installed file cleanly.

### Done when
```bash
rm -rf /tmp/tema-make-check && make install DESTDIR=/tmp/tema-make-check && test -f /tmp/tema-make-check/usr/local/share/wayland-sessions/tema.desktop && grep -qx 'Exec=/usr/local/bin/tema' /tmp/tema-make-check/usr/local/share/wayland-sessions/tema.desktop && make uninstall DESTDIR=/tmp/tema-make-check && test ! -e /tmp/tema-make-check/usr/local/share/wayland-sessions/tema.desktop && rm -rf /tmp/tema-make-check
```

**Commit:** `build: add Makefile and Wayland session file data/tema.desktop`

---

## Phase 2: Decouple `bspwm` from `systemd --user` `default.target`, remove stale symlinks, and add `bspwm-session`

**Goal:** Stop `default.target` and `config.fish` from auto-launching Xorg/bspwm on every login, remove stale `~/.local/bin/tema-*` symlinks that shadow `/usr/local/bin/`, and create `~/.local/bin/bspwm-session` with clean `bspc quit` exit handling, full service teardown, and Wayland/D-Bus environment scrubbing.

**Edit:**
- `/home/sebastien/.config/systemd/user/default.target` (remove symlink)
- `/home/sebastien/.local/bin/tema-shell` (remove stale symlink if present)
- `/home/sebastien/.local/bin/tema-settings` (remove stale symlink if present)
- `/home/sebastien/.config/fish/config.fish`
- `/home/sebastien/.local/bin/bspwm-session` (new, executable `0755`)

### Contracts
`/home/sebastien/.local/bin/bspwm-session`:
```sh
#!/bin/sh
set -eu

VT="${XDG_VTNR:-1}"
export DISPLAY=":0"
export XDG_CURRENT_DESKTOP="bspwm"
export XDG_SESSION_TYPE="x11"

if [ ! -s "$HOME/.Xauthority" ] && command -v xauth >/dev/null 2>&1 && command -v mcookie >/dev/null 2>&1; then
    xauth add :0 . "$(mcookie)" >/dev/null 2>&1 || true
fi

# Scrub any leftover Wayland/Tema variables from a prior session in this boot.
systemctl --user unset-environment WAYLAND_DISPLAY TEMA_SOCK 2>/dev/null || true
systemctl --user import-environment \
    DISPLAY XDG_VTNR XDG_SEAT XDG_SESSION_CLASS XDG_RUNTIME_DIR XDG_SESSION_ID \
    XDG_CURRENT_DESKTOP XDG_SESSION_TYPE
if command -v dbus-update-activation-environment >/dev/null 2>&1; then
    dbus-update-activation-environment --systemd \
        DISPLAY XDG_VTNR XDG_SEAT XDG_SESSION_CLASS XDG_RUNTIME_DIR XDG_SESSION_ID \
        XDG_CURRENT_DESKTOP XDG_SESSION_TYPE 2>/dev/null || true
fi

XORG_PID=""
cleanup() {
    trap - EXIT INT TERM HUP
    # Stop targets and all X11/bspwm services explicitly (units do not declare PartOf=).
    systemctl --user stop \
        user.target bspwm.target xorg.target \
        bspwm.service sxhkd.service xrdb.service xorg.service \
        bspwm-manager.service emacs.service feh.service hidebar.service \
        picom.service polybar.service redshift.service wired.service \
        2>/dev/null || true
    if [ -n "$XORG_PID" ] && kill -0 "$XORG_PID" 2>/dev/null; then
        kill "$XORG_PID" 2>/dev/null || true
        wait "$XORG_PID" 2>/dev/null || true
    fi
}
trap cleanup EXIT INT TERM HUP

/usr/bin/Xorg :0 "vt${VT}" \
    -auth "$HOME/.Xauthority" -nolisten tcp \
    -background none -noreset -keeptty -novtswitch &
XORG_PID=$!

# Wait up to 10s for Xorg socket before starting user.target (xorg.target -> bspwm.target).
i=0
while [ ! -S /tmp/.X11-unix/X0 ] && [ "$i" -lt 100 ]; do
    if ! kill -0 "$XORG_PID" 2>/dev/null; then
        exit 1
    fi
    sleep 0.1
    i=$((i + 1))
done
[ -S /tmp/.X11-unix/X0 ] || exit 1

systemctl --user start user.target bspwm.service

# Monitor both Xorg and bspwm.service so `bspc quit` cleanly exits the session
# and returns to tuigreet (Xorg runs with -noreset and would otherwise stay open).
while kill -0 "$XORG_PID" 2>/dev/null && systemctl --user is-active --quiet bspwm.service; do
    sleep 0.5
done
```

### Steps
1. Remove the symlink `/home/sebastien/.config/systemd/user/default.target` (do NOT delete `user.target`, `bspwm.target`, `xorg.target`, or `default.target.wants/`).
2. Remove stale symlinks `/home/sebastien/.local/bin/tema-shell` and `/home/sebastien/.local/bin/tema-settings` (and any other `~/.local/bin/tema*` / `pinentry-tema` / `xdg-desktop-portal-tema` symlinks if present) so `/usr/local/bin/` is never shadowed.
3. Run `systemctl --user daemon-reload`.
4. In `/home/sebastien/.config/fish/config.fish` (`L1–8`):
   - Comment out the `if status is-login; and test "x$XDG_VTNR" = "x1" ... end` Xorg auto-exec block with a short note (`# Disabled: X11/bspwm is now launched via greetd -> bspwm-session`).
5. Write `/home/sebastien/.local/bin/bspwm-session` with the exact script above and `chmod 755 /home/sebastien/.local/bin/bspwm-session`.

### Tests
- `sh -n /home/sebastien/.local/bin/bspwm-session`
- `test -x /home/sebastien/.local/bin/bspwm-session`
- `test ! -L /home/sebastien/.config/systemd/user/default.target`
- `test ! -e /home/sebastien/.local/bin/tema-shell && test ! -e /home/sebastien/.local/bin/tema-settings`
- `fish -n /home/sebastien/.config/fish/config.fish`

### Done when
```bash
sh -n /home/sebastien/.local/bin/bspwm-session && test -x /home/sebastien/.local/bin/bspwm-session && test ! -L /home/sebastien/.config/systemd/user/default.target && test ! -e /home/sebastien/.local/bin/tema-shell && test ! -e /home/sebastien/.local/bin/tema-settings && fish -n /home/sebastien/.config/fish/config.fish && systemctl --user daemon-reload
```

**Commit:** *(No repo commit — user dotfiles only.)*

---

## Phase 3: Stage audited system `greetd` setup script & `bspwm.desktop`

**Goal:** Create a clean, idempotent, auditable root setup script (`scripts/setup-greetd.sh`) that verifies release binaries are built, ensures `greetd` + `tuigreet` are installed, runs `make install`, installs `/usr/local/bin/bspwm-session` + `/usr/local/share/xsessions/bspwm.desktop`, writes `/etc/greetd/config.toml` (`user = "greetd"`), runs SELinux `restorecon -RF`, and switches systemd to `greetd.service` + `graphical.target`.

**Edit:**
- `scripts/setup-greetd.sh` (new, executable `0755`; `scripts/` directory will be created)

### Contracts
`/etc/greetd/config.toml` written by `scripts/setup-greetd.sh`:
```toml
[terminal]
vt = 1

[default_session]
command = "tuigreet --time --remember --remember-session --sessions /usr/local/share/wayland-sessions:/usr/share/wayland-sessions --xsessions /usr/local/share/xsessions --no-xsession-wrapper --cmd /usr/local/bin/tema"
user = "greetd"
```

`/usr/local/share/xsessions/bspwm.desktop` written by `scripts/setup-greetd.sh` (replacing the existing `/usr/local/share/xsessions/bspwm.desktop` that had `Exec=bspwm`):
```ini
[Desktop Entry]
Name=bspwm
Comment=Binary Space Partitioning Window Manager
Exec=/usr/local/bin/bspwm-session
Type=Application
DesktopNames=bspwm
```

### Steps
1. Create `scripts/setup-greetd.sh` (`#!/bin/sh`, `set -eu`):
   - Require `id -u` == `0` (print `Run with sudo: sudo ./scripts/setup-greetd.sh` and exit 1 otherwise).
   - Resolve `REPO_DIR` from the script's directory and `TARGET_USER="${SUDO_USER:-sebastien}"` + `TARGET_HOME="$(getent passwd "$TARGET_USER" | cut -d: -f6)"`.
   - Preflight check: verify all 10 binaries in `Makefile`'s `ALL_BINS` (`tema`, `temactl`, `tema-shell`, `tema-settings`, `tema-lock`, `tema-greeter`, `tema-annotate`, `tema-monitor`, `pinentry-tema`, `xdg-desktop-portal-tema`) exist under `"$REPO_DIR/target/release/"` AND `"$TARGET_HOME/.local/bin/bspwm-session"` exists before modifying any system files; if any is missing, print `Run 'make build' first` (or Phase 2 hint) and exit 1.
   - Step 1: `rpm -q greetd tuigreet >/dev/null 2>&1 || dnf install -y greetd tuigreet`.
   - Step 2: `make -C "$REPO_DIR" install` (installs all 10 binaries, 4 portal files, and `/usr/local/share/wayland-sessions/tema.desktop`).
   - Step 3: `install -d /usr/local/share/xsessions`, `install -m 755 "$TARGET_HOME/.local/bin/bspwm-session" /usr/local/bin/bspwm-session`, and write `/usr/local/share/xsessions/bspwm.desktop` (`0644`).
   - Step 4: Back up existing `/etc/greetd/config.toml` to `/etc/greetd/config.toml.bak` (if present and `.bak` does not already exist) and write `/etc/greetd/config.toml` (`0644`).
   - Step 5: If `command -v restorecon >/dev/null 2>&1`, run `restorecon -RF /usr/local/bin /usr/local/libexec /usr/local/lib/systemd/user /usr/local/share/dbus-1/services /usr/local/share/xdg-desktop-portal /usr/local/share/wayland-sessions /usr/local/share/xsessions /etc/greetd`.
   - Step 6: `systemctl disable gdm.service 2>/dev/null || true`, `systemctl enable --force greetd.service`, `systemctl enable getty@tty2.service`, `systemctl set-default graphical.target`.
   - Print a clear summary of installed paths and remind the user to reboot (or run `sudo systemctl isolate graphical.target` from a TTY) to enter `greetd`.
2. Verify `sh -n scripts/setup-greetd.sh`, `test -x scripts/setup-greetd.sh`, and non-root guard exit status.
3. Hand the user the single command `sudo ./scripts/setup-greetd.sh` to run with their password.

### Tests
- `sh -n scripts/setup-greetd.sh`
- `test -x scripts/setup-greetd.sh`
- Non-root guard check: `./scripts/setup-greetd.sh` exits non-zero without modifying anything.

### Done when
```bash
sh -n scripts/setup-greetd.sh && test -x scripts/setup-greetd.sh && ! ./scripts/setup-greetd.sh >/dev/null 2>&1
```

**Commit:** `scripts: add setup-greetd.sh for greetd + tuigreet dual Tema/bspwm setup`
