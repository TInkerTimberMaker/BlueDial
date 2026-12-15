#!/usr/bin/env bash
#
# Blue Dial installer for a Raspberry Pi running Raspberry Pi OS (64-bit,
# Bookworm or later). Run it as your ordinary user, not as root; it asks for
# sudo where it needs it.
#
# What it does, in order:
#   1. installs the packages needed to build and run (apt)
#   2. fetches Blue Dial's source and puts its picture on the screen, for the
#      rest of the install and for every start after it
#   3. downloads headless Plexamp into ~/plexamp
#   4. installs the version of Node.js that this Plexamp was built for, and
#      sets Plexamp up as a service
#   5. installs Rust if it is missing, then builds Blue Dial
#   6. installs Blue Dial as a service that starts on the screen at boot
#
# It is safe to run again: steps that are already done are skipped, and a
# second run updates Blue Dial to the latest code.
#
# Read it before you run it. It changes system settings: it adds two services,
# a narrow sudo rule, a boot picture, and (after asking) sets the Pi to boot
# without a desktop.

set -euo pipefail

REPO="${FACEPLATE_REPO:-https://github.com/TinkerTimberMaker/BlueDial.git}"
SOURCE="${FACEPLATE_SOURCE:-$HOME/faceplate}"
# Used only if the version Plexamp wants cannot be read from the download.
NODE_FALLBACK=20

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
fail() { printf '\n\033[1;31mStopped: %s\033[0m\n' "$*" >&2; exit 1; }

# Ask a yes/no question on the terminal, even when this script arrives through a pipe.
ask() {
    local answer
    if [ "${FACEPLATE_YES:-0}" = "1" ]; then return 0; fi
    if [ ! -r /dev/tty ]; then return 1; fi
    read -r -p "$1 [y/N] " answer < /dev/tty || return 1
    [ "$answer" = "y" ] || [ "$answer" = "Y" ]
}

# ---- checks ---------------------------------------------------------------

[ "$(id -u)" -ne 0 ] || fail "run this as your ordinary user, not as root or with sudo."
command -v apt-get >/dev/null || fail "this installer needs apt (Raspberry Pi OS or Debian)."
[ "$(uname -m)" = "aarch64" ] || fail "a 64-bit system is needed (this one is $(uname -m)). Install the 64-bit Raspberry Pi OS."
sudo -v || fail "sudo is needed."

ME="$(id -un)"
MY_ID="$(id -u)"

# Blue Dial draws straight to the screen, so a desktop must not be holding it.
# Asked now, so that the rest can run unattended.
#   DESKTOP: none (no desktop starts at boot), off (it did, and is being turned
#   off), kept (it does, and stays)
DESKTOP=none
if [ "$(systemctl get-default)" != "multi-user.target" ]; then
    echo
    echo "This Pi starts a desktop at boot. Blue Dial draws straight to the screen and"
    echo "cannot share it with a desktop."
    if ask "Set the Pi to start without the desktop? (Undo with: sudo systemctl set-default graphical.target)"; then
        sudo systemctl set-default multi-user.target
        DESKTOP=off
    else
        DESKTOP=kept
    fi
fi

# A line of text under the picture on the Pi's own screen, once it is showing.
SPLASH_UP=0
show() {
    if [ "$SPLASH_UP" = "1" ]; then sudo plymouth display-message --text="$1" 2>/dev/null || true; fi
}

# ---- 1. packages ----------------------------------------------------------

say "Installing packages"
sudo apt-get update
sudo apt-get install -y \
    build-essential pkg-config git curl jq bzip2 ca-certificates \
    libfontconfig-dev libxkbcommon-dev libinput-dev libudev-dev \
    libgbm-dev libdrm-dev libegl-dev libgles-dev \
    pipewire pipewire-pulse pipewire-alsa wireplumber pulseaudio-utils libspa-0.2-bluetooth \
    bluez

# The sound server runs for this user from boot, without anyone logging in.
sudo loginctl enable-linger "$ME"
# The screen, the touch panel and speaker buttons are reached through these groups.
sudo usermod -aG video,render,input,audio "$ME"

# ---- 2. source and picture ------------------------------------------------

if [ -f "$SOURCE/Cargo.toml" ]; then
    say "Updating Blue Dial's source in $SOURCE"
    if [ -d "$SOURCE/.git" ]; then git -C "$SOURCE" pull --ff-only; fi
else
    say "Fetching Blue Dial into $SOURCE"
    git clone --depth 1 "$REPO" "$SOURCE"
fi

# The picture shown while the Pi starts, in place of the system's own. None of
# this stops the install if it goes wrong: the player works without it.
if [ -f "$SOURCE/ui/splash.png" ] && command -v plymouth >/dev/null; then
    say "Setting the picture shown while the Pi starts"
    theme=/usr/share/plymouth/themes/faceplate
    # Already in place from an earlier run? Then the slow rebuild below is skipped.
    same=0
    if cmp -s "$SOURCE/ui/splash.png" "$theme/splash.png" && cmp -s "$SOURCE/boot/faceplate.script" "$theme/faceplate.script" \
        && [ "$(sudo plymouth-set-default-theme 2>/dev/null)" = "faceplate" ]; then
        same=1
    fi
    if [ "$same" = "1" ]; then
        echo "Already set."
    elif sudo install -d "$theme" \
        && sudo install -m 644 "$SOURCE/boot/faceplate.plymouth" "$SOURCE/boot/faceplate.script" "$theme/" \
        && sudo install -m 644 "$SOURCE/ui/splash.png" "$theme/splash.png"; then
        # -R rebuilds the start-up image, so the picture is there from the first moment.
        sudo plymouth-set-default-theme -R faceplate || echo "The picture could not be set; the system's own stays."
        grep -qw splash /boot/firmware/cmdline.txt 2>/dev/null \
            || echo "Note: this system does not show a picture while starting (no 'splash' in /boot/firmware/cmdline.txt)."
    fi

    # Put it on the screen now, for the rest of the install, when nothing else
    # is using the screen. A desktop being turned off is stopped first, but only
    # from an SSH session: stopping it from a window inside it would stop this too.
    if [ "$DESKTOP" = "off" ] && [ -n "${SSH_CONNECTION:-}" ]; then
        sudo systemctl stop display-manager.service 2>/dev/null || true
        DESKTOP=stopped
    fi
    if [ "$DESKTOP" = "none" ] || [ "$DESKTOP" = "stopped" ]; then
        if ! systemctl is-active --quiet faceplate 2>/dev/null && ! sudo plymouth --ping 2>/dev/null; then
            if sudo plymouthd --mode=boot 2>/dev/null && sudo plymouth show-splash 2>/dev/null; then
                SPLASH_UP=1
            fi
        fi
    fi
fi
show "Installing. This takes about fifteen minutes."

# ---- 3. Plexamp -----------------------------------------------------------

if [ -f "$HOME/plexamp/js/index.js" ]; then
    say "Plexamp is already in ~/plexamp"
else
    say "Downloading headless Plexamp"
    show "Installing: fetching Plexamp"
    url="$(curl -fsSL https://plexamp.plex.tv/headless/version.json | jq -r '.updateUrl')"
    case "$url" in
        https://plexamp.plex.tv/*) ;;
        *) fail "could not find the Plexamp download." ;;
    esac
    work="$(mktemp -d)"
    curl -fL "$url" -o "$work/plexamp.tar.bz2"
    tar -xjf "$work/plexamp.tar.bz2" -C "$HOME"
    rm -r "$work"
    [ -f "$HOME/plexamp/js/index.js" ] || fail "the Plexamp download did not unpack as expected."
fi

# ---- 4. Node.js -----------------------------------------------------------

# Plexamp's sound engine is built for exactly one version of Node.js and will
# not load in any other. The engine itself says which: it carries the number of
# the Node "module version" it was built against.
node_for_plexamp() {
    local engine="$HOME/plexamp/treble/linux-arm64/treble.node" abi=""
    if [ -f "$engine" ]; then
        abi="$(grep -a -o -E 'node_register_module_v[0-9]+' "$engine" | head -n 1 | grep -o -E '[0-9]+$' || true)"
    fi
    case "$abi" in
        108) echo 18 ;;
        115) echo 20 ;;
        127) echo 22 ;;
        137) echo 24 ;;
        *) echo "$NODE_FALLBACK" ;;
    esac
}
NODE_MAJOR="$(node_for_plexamp)"

if command -v node >/dev/null && [ "$(node -v | cut -d. -f1)" = "v$NODE_MAJOR" ]; then
    say "Node.js $(node -v) is already installed, which is what this Plexamp wants"
else
    say "Installing Node.js $NODE_MAJOR (the version this Plexamp was built for)"
    show "Installing: Node.js for Plexamp"
    curl -fsSL "https://deb.nodesource.com/setup_${NODE_MAJOR}.x" | sudo -E bash -
    sudo apt-get install -y nodejs
fi

say "Setting up the Plexamp service"
sudo tee /etc/systemd/system/plexamp.service >/dev/null <<UNIT
[Unit]
Description=Plexamp
After=network-online.target
Requires=network-online.target

[Service]
Type=simple
User=$ME
WorkingDirectory=$HOME/plexamp
ExecStart=/usr/bin/node $HOME/plexamp/js/index.js
# Lets Plexamp find the sound server, so the meters and Bluetooth speakers work.
Environment=XDG_RUNTIME_DIR=/run/user/$MY_ID
Restart=on-failure

[Install]
WantedBy=multi-user.target
UNIT

# ---- 5. build Blue Dial ---------------------------------------------------

if ! command -v cargo >/dev/null && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
    say "Installing Rust"
    show "Installing: Rust, to build Blue Dial"
    curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
fi
export PATH="$HOME/.cargo/bin:$PATH"

show "Installing: building Blue Dial. This is the long part, about ten minutes."
say "Building Blue Dial (about ten minutes the first time on a Pi 5, longer on a Pi 4)"
build() {
    (cd "$SOURCE" && CARGO_PROFILE_RELEASE_LTO=off cargo build --release -j 2)
}

# Reads what cargo prints and puts its progress line on the splash picture,
# once a second: "Building [=====>    ] 594/687" with the names on a line below.
progress_to_splash() {
    local piece last=-1
    while IFS= read -r -d $'\r' piece; do
        piece="${piece##*$'\n'}"
        piece="${piece//$'\e[K'/}"
        piece="${piece#"${piece%%[![:space:]]*}"}"
        case "$piece" in
            "Building ["*)
                if [ "$SECONDS" != "$last" ]; then
                    last=$SECONDS
                    # "Building [==>  ] 594/687" | "the pieces being built"
                    case "$piece" in
                        *": "*) show "${piece%%: *}|${piece#*: }" ;;
                        *) show "$piece| " ;;
                    esac
                fi
                ;;
        esac
    done
}

if [ "$SPLASH_UP" = "1" ]; then
    # Cargo only draws its progress line for a terminal unless told otherwise.
    export CARGO_TERM_PROGRESS_WHEN=always CARGO_TERM_PROGRESS_WIDTH=76
    build 2>&1 | tee >(progress_to_splash)
    [ "${PIPESTATUS[0]}" = "0" ] || exit 1
    show "Installing: finishing up"
else
    build
fi

# ---- 6. install Blue Dial -------------------------------------------------

say "Installing Blue Dial"
show "Nearly there"
sudo install -m 755 "$SOURCE/target/release/faceplate" /usr/local/bin/faceplate

sudo tee /etc/systemd/system/faceplate.service >/dev/null <<UNIT
[Unit]
Description=Blue Dial touch screen for Plexamp
After=plexamp.service systemd-user-sessions.service plymouth-start.service
Wants=plexamp.service
# Blue Dial takes the screen over from the start-up picture itself (below), so
# the system must not clear that picture first and show a console in between.
Conflicts=plymouth-quit.service
After=plymouth-quit.service
OnFailure=plymouth-quit.service
# It is started again however often it stops: left to the default, a few quick
# failures in a row (a screen that is slow to come up) would leave it stopped for good.
StartLimitIntervalSec=0

[Service]
User=$ME
Environment=SLINT_BACKEND=linuxkms-femtovg
# The start-up picture lets go of the screen but stays on it...
ExecStartPre=+-/usr/bin/plymouth deactivate
ExecStart=/usr/local/bin/faceplate
# ...and is dismissed once Blue Dial has had time to draw over it.
ExecStartPost=+-/bin/sh -c 'plymouth --ping && { sleep 5; plymouth quit --retain-splash; }'
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
UNIT

# The buttons on the screen that restart things, sign the player in and out, and
# switch Bluetooth on and off need these commands, and only these, without a password.
rule="$(mktemp)"
cat > "$rule" <<RULE
$ME ALL=(root) NOPASSWD: /usr/bin/systemctl restart plexamp, /usr/bin/systemctl stop plexamp, /usr/bin/systemctl start plexamp, /usr/bin/systemctl restart faceplate, /usr/bin/systemctl reboot, /usr/bin/systemctl enable --now bluetooth, /usr/bin/systemctl disable --now bluetooth
RULE
if sudo visudo -cf "$rule" >/dev/null; then
    sudo install -m 440 -o root -g root "$rule" /etc/sudoers.d/faceplate
else
    echo "The sudo rule did not pass its check and was not installed; the restart buttons may not work."
fi
rm -f "$rule"

sudo systemctl daemon-reload
sudo systemctl enable plexamp faceplate

if [ "$DESKTOP" = "kept" ]; then
    say "Left as it is. Blue Dial is installed but will not appear until the desktop is off."
    exit 0
fi
if [ "$DESKTOP" = "off" ]; then
    # The desktop is still on the screen: it goes at the next start.
    say "Done. Restart the Pi to finish: sudo reboot"
    exit 0
fi

sudo systemctl restart plexamp || true
sudo systemctl restart faceplate
# Should the picture still be up (Blue Dial did not start), take it down.
if [ "$SPLASH_UP" = "1" ]; then
    sleep 2
    if sudo plymouth --ping 2>/dev/null; then sudo plymouth quit 2>/dev/null || true; fi
fi

say "Done"
echo "The screen should now show a short code. On a phone, go to plex.tv/link,"
echo "sign in to Plex and enter the code; the player starts by itself."
echo "If the screen stays dark, see Troubleshooting in the README."
