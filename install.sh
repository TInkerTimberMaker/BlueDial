#!/usr/bin/env bash
#
# Faceplate installer for a Raspberry Pi running Raspberry Pi OS (64-bit,
# Bookworm or later). Run it as your ordinary user, not as root; it asks for
# sudo where it needs it.
#
# What it does, in order:
#   1. installs the packages needed to build and run (apt)
#   2. downloads headless Plexamp into ~/plexamp
#   3. installs the version of Node.js that this Plexamp was built for, and
#      sets Plexamp up as a service
#   4. installs Rust if it is missing, then builds Faceplate from this repository
#   5. installs Faceplate as a service that starts on the screen at boot
#
# It is safe to run again: steps that are already done are skipped, and a
# second run updates Faceplate to the latest code.
#
# Read it before you run it. It changes system settings: it adds two services,
# a narrow sudo rule, and (after asking) sets the Pi to boot without a desktop.

set -euo pipefail

REPO="${FACEPLATE_REPO:-https://github.com/TinkerTimberMaker/Faceplate.git}"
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

# ---- 2. Plexamp -----------------------------------------------------------

if [ -f "$HOME/plexamp/js/index.js" ]; then
    say "Plexamp is already in ~/plexamp"
else
    say "Downloading headless Plexamp"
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

# ---- 3. Node.js -----------------------------------------------------------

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

# ---- 4. build Faceplate ---------------------------------------------------

if ! command -v cargo >/dev/null && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
    say "Installing Rust"
    curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
fi
export PATH="$HOME/.cargo/bin:$PATH"

if [ -f "$SOURCE/Cargo.toml" ]; then
    say "Updating Faceplate's source in $SOURCE"
    if [ -d "$SOURCE/.git" ]; then git -C "$SOURCE" pull --ff-only; fi
else
    say "Fetching Faceplate into $SOURCE"
    git clone --depth 1 "$REPO" "$SOURCE"
fi

say "Building Faceplate (about ten minutes the first time on a Pi 5, longer on a Pi 4)"
(cd "$SOURCE" && CARGO_PROFILE_RELEASE_LTO=off cargo build --release -j 2)

# ---- 5. install Faceplate -------------------------------------------------

say "Installing Faceplate"
sudo install -m 755 "$SOURCE/target/release/faceplate" /usr/local/bin/faceplate

sudo tee /etc/systemd/system/faceplate.service >/dev/null <<UNIT
[Unit]
Description=Faceplate touch screen for Plexamp
After=plexamp.service systemd-user-sessions.service
Wants=plexamp.service

[Service]
User=$ME
Environment=SLINT_BACKEND=linuxkms-femtovg
ExecStart=/usr/local/bin/faceplate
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

# Faceplate draws straight to the screen, so a desktop must not be holding it.
if [ "$(systemctl get-default)" != "multi-user.target" ]; then
    echo
    echo "This Pi starts a desktop at boot. Faceplate draws straight to the screen and"
    echo "cannot share it with a desktop."
    if ask "Set the Pi to start without the desktop? (Undo with: sudo systemctl set-default graphical.target)"; then
        sudo systemctl set-default multi-user.target
        say "Done. Restart the Pi to finish: sudo reboot"
        exit 0
    fi
    say "Left as it is. Faceplate is installed but will not appear until the desktop is off."
    exit 0
fi

sudo systemctl restart plexamp || true
sudo systemctl restart faceplate

say "Done"
echo "The screen should now show a short code. On a phone, go to plex.tv/link,"
echo "sign in to Plex and enter the code; the player starts by itself."
echo "If the screen stays dark, see Troubleshooting in the README."
