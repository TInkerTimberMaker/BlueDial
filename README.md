# Blue Dial

A touch-screen front for [Plexamp](https://www.plex.tv/plexamp/) on a Raspberry Pi. It turns a Pi and a small HDMI touchscreen into a music player that looks and behaves like a piece of hi-fi: big controls, real meters, a radio dial for your own library, and no keyboard or mouse.

Headless Plexamp does the playing. Blue Dial is the face: a native app (Rust and [Slint](https://slint.dev)) that draws straight to the screen and talks to Plexamp and your Plex server over the local network.

![Now Playing](docs/screenshots/now-playing.jpg)

Blue Dial is an independent project. It is not made by, endorsed by or affiliated with Plex.

## What it does

| | |
|---|---|
| ![Library tuner](docs/screenshots/tuner.jpg) | ![Home](docs/screenshots/home.jpg) |
| **Library tuner.** Genres and decades from your own library sit on an FM dial. Tune with the knob or the presets; there is static between stations. | **Home.** Plexamp's stations, recently added and recently played albums, and stations you have saved from a song. |
| ![Equalizer](docs/screenshots/equalizer.jpg) | ![Library](docs/screenshots/library.jpg) |
| **Equalizer.** Ten bands, with ready-made settings such as Rock, Jazz and Vocal. | **Library.** Artists, albums, tracks, playlists, genres, styles, moods, labels and folders, with search. |
| ![Visualizers](docs/screenshots/visualizers.jpg) | ![LED Spectrum](docs/screenshots/spectrum.jpg) |
| **Visualizers.** Fourteen instruments in five families: meters, analyzers, oscilloscopes, light shows and mechanical. Star your favorites. | **Full screen.** Each one fills the glass and follows the actual sound. |
| ![Nixie Tubes](docs/screenshots/nixie.jpg) | ![Reel-to-Reel](docs/screenshots/reels.jpg) |
| **Nixie Tubes.** A spectrum in glowing glass. | **Reel-to-Reel.** The tape winds across as the song plays. |

Also:

- **Now Playing** with cover, ratings, lyrics, a seek bar and stereo meters that follow the actual sound.
- **Radio from any song**: start a station of similar music, and save it to Home.
- **Jukebox**: guests scan a code on the screen, then add songs and vote from their phones. It works only on your own network, and guests cannot skip, remove or change anything else.
- **Bluetooth speakers**: pair and switch from the screen; the last speaker reconnects after a restart. A speaker's own buttons work too.
- **A screensaver**, and one look throughout: studio equipment in brushed metal, glass and seated keys.
- **Sign in on the screen** with a four-character code. No terminal, no keyboard.

## What you need

- **A Raspberry Pi 5** with the 64-bit Raspberry Pi OS (Bookworm or later). It has only been tested on a Pi 5 with 4 GB. A Pi 4 will probably do; see [Other Pi models](#other-pi-models).
- **A touchscreen.** The layout is drawn for **1024 x 600**. Other sizes are untested.
- **Something to play through**: a USB sound card or DAC, HDMI audio, or a Bluetooth speaker.
- **A good power supply.** On a Pi 5 use the official 27 W supply or another that delivers 5 A. A weak one causes under-voltage warnings and Bluetooth dropouts.
- **A Plex Media Server** with a music library, on the same network.
- **Plex Pass.** Headless Plexamp requires it.

This guide assumes the Pi is already set up: running, on your network, and reachable over SSH. Everything below is typed into an SSH session.

### Other Pi models

Blue Dial has been built, run and measured on one board only: a Raspberry Pi 5 with 4 GB. There it holds about 180 to 195 MB of memory, and with the screensaver up it uses between 3.5% and 15% of one processor core, depending on the screensaver. Everything below is an estimate, not a test result.

| Board | Likely to work? | Why |
|---|---|---|
| Pi 5, any memory size | Yes (tested on 4 GB) | |
| Pi 4, 4 GB or 8 GB | Very likely | Same family of graphics driver. Each core is roughly a third to half as fast, which still leaves plenty of room. |
| Pi 4, 2 GB | Probably | Running it should be fine. Building it on the card is the tight part. |
| Pi 3B+ (1 GB) | Doubtful | The installer builds Blue Dial from source, which is likely to run out of memory or take hours. The processor is around a fifth as fast per core, and the older graphics chip is untested. |
| Pi Zero 2 W | No | The Pi 3's processor with half the memory. |

Plexamp has its own requirements, which are not covered here. If you try another board, a report of how it went is welcome.

### Setting up the screen

Get the screen showing a picture and responding to touch before you start. That part depends on your particular screen, so follow its instructions. Most small HDMI touchscreens report their own size and send touch over a separate USB cable, and work as soon as they are plugged in.

Blue Dial was developed on [this 1024 x 600 HDMI touchscreen](https://www.amazon.com/dp/B0CJNKFVPY), with touch over USB. On a fresh Raspberry Pi OS it needed no setting up at all.

## Install

### The quick way

The installer sets up everything on a fresh Raspberry Pi OS: the packages, Node.js, Plexamp, Rust, Blue Dial and the services that start them at boot. It asks before it turns the desktop off, and it replaces the picture the Pi shows while starting with Blue Dial's own.

Read [install.sh](install.sh) first. It is short, and you should not run a script from the internet that you have not looked at. Then, on the Pi:

```bash
curl -fsSL https://raw.githubusercontent.com/TinkerTimberMaker/BlueDial/main/install.sh | bash
```

Run it as your ordinary user, not with `sudo`. The first build takes around ten minutes on a Pi 5. When it finishes, go to [First start](#first-start).

### By hand

These are the same steps the installer takes.

**1. Packages.** Build tools, the libraries Blue Dial draws and listens with, the sound server and Bluetooth:

```bash
sudo apt update
```

```bash
sudo apt install -y build-essential pkg-config git curl jq bzip2 libfontconfig-dev libxkbcommon-dev libinput-dev libudev-dev libgbm-dev libdrm-dev libegl-dev libgles-dev pipewire pipewire-pulse pipewire-alsa wireplumber pulseaudio-utils libspa-0.2-bluetooth bluez
```

Let the sound server run from boot without anyone logging in, and give your user access to the screen and touch panel:

```bash
sudo loginctl enable-linger $USER
```

```bash
sudo usermod -aG video,render,input,audio $USER
```

**2. Node.js 20.** Plexamp's sound engine is built for exactly one version of Node.js and will not load in any other. For Plexamp 4.13 that is version 20. (The installer reads the right version from the Plexamp download, so it follows along if a later Plexamp moves on.)

```bash
curl -fsSL https://deb.nodesource.com/setup_20.x | sudo -E bash -
```

```bash
sudo apt install -y nodejs
```

**3. Plexamp.** Download the headless build and unpack it into your home folder:

```bash
curl -fL "$(curl -fsSL https://plexamp.plex.tv/headless/version.json | jq -r .updateUrl)" -o plexamp.tar.bz2
```

```bash
tar -xjf plexamp.tar.bz2 -C ~ && rm plexamp.tar.bz2
```

Create `/etc/systemd/system/plexamp.service`, putting your own user name and user number (`id -u`, usually 1000) in place of `pi` and `1000`:

```ini
[Unit]
Description=Plexamp
After=network-online.target
Requires=network-online.target

[Service]
Type=simple
User=pi
WorkingDirectory=/home/pi/plexamp
ExecStart=/usr/bin/node /home/pi/plexamp/js/index.js
Environment=XDG_RUNTIME_DIR=/run/user/1000
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

The `XDG_RUNTIME_DIR` line matters: it is how Plexamp finds the sound server, which the meters and Bluetooth speakers depend on.

You do not need to sign Plexamp in from the terminal. Blue Dial does that on the screen.

**4. Build Blue Dial.** Install Rust, fetch the source and build:

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
```

```bash
git clone https://github.com/TinkerTimberMaker/BlueDial.git ~/faceplate
```

```bash
cd ~/faceplate && CARGO_PROFILE_RELEASE_LTO=off ~/.cargo/bin/cargo build --release -j 2
```

```bash
sudo install -m 755 ~/faceplate/target/release/faceplate /usr/local/bin/faceplate
```

**5. The Blue Dial service.** Create `/etc/systemd/system/faceplate.service`, again with your own user name. (The installer's version has a few more lines, which hand the screen over from the start-up picture without a flash of console; see [install.sh](install.sh) if you want them.)

```ini
[Unit]
Description=Blue Dial touch screen for Plexamp
After=plexamp.service systemd-user-sessions.service
Wants=plexamp.service
StartLimitIntervalSec=0

[Service]
User=pi
Environment=SLINT_BACKEND=linuxkms-femtovg
ExecStart=/usr/local/bin/faceplate
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
```

**6. Permission for the on-screen buttons.** Restart Plexamp, Restart System, signing in and out, and the Bluetooth switch run a handful of `systemctl` commands through `sudo`. On a standard Raspberry Pi OS your user can already do that without a password. If yours cannot, add this one line as `/etc/sudoers.d/faceplate` (edit it with `sudo visudo -f /etc/sudoers.d/faceplate`, and put your user name in place of `pi`):

```text
pi ALL=(root) NOPASSWD: /usr/bin/systemctl restart plexamp, /usr/bin/systemctl stop plexamp, /usr/bin/systemctl start plexamp, /usr/bin/systemctl restart faceplate, /usr/bin/systemctl reboot, /usr/bin/systemctl enable --now bluetooth, /usr/bin/systemctl disable --now bluetooth
```

**7. No desktop.** Blue Dial draws straight to the screen and cannot share it with a desktop. Set the Pi to start without one, then turn everything on and restart:

```bash
sudo systemctl set-default multi-user.target
```

```bash
sudo systemctl enable plexamp faceplate
```

```bash
sudo reboot
```

## First start

![Sign in](docs/screenshots/sign-in.jpg)

A player that is not signed in shows a four-character code.

1. On a phone or computer, scan the code on the screen or go to **plex.tv/link**.
2. Sign in to Plex and enter the four characters.
3. Within a few seconds the player signs in and restarts itself. That is all.

The player is called **Blue Dial** to begin with. To give it a different name (the one other Plex apps see), tap **Rename** before you enter the code.

A new player starts at 45% volume, with the equalizer on and set to **Signature**.

Then set the sound:

- Open **Settings > Plexamp settings** and choose the audio output. Choose **Default** if you want the meters and Bluetooth speakers to work: that sends the sound through the Pi's sound server, where Blue Dial can see it. A device chosen directly bypasses both.
- If you use a Bluetooth speaker, pair it under **Settings > Bluetooth**.

## Finding your way around

- **Now Playing**: swipe sideways to move between cards (up next, jukebox, visualizers, equalizer, stats). Choose which cards appear, and in what order, under **Settings > Cards**.
- **Tuner**: turn the knob or drag the dial. Hold a preset key to store the station that is on. Each station follows a clock, so coming back to one finds it further along, like a broadcast. The stations are listed in [docs/tuner-stations.md](docs/tuner-stations.md); a station with nothing in your library is left off the dial.
- **Jukebox**: guests on your Wi-Fi scan the code on its card. It is on to begin with; switch it off on the card or under **Settings > Jukebox**.
- **Settings > Plex account**: who is signed in, and Sign out.
- **From a laptop**: Plexamp's own web page is at `http://raspberrypi.local:32500` (use your Pi's name in place of `raspberrypi`). Raspberry Pi OS announces that name on the network by itself.

## Updating

Run the installer again, or by hand:

```bash
cd ~/faceplate && git pull && CARGO_PROFILE_RELEASE_LTO=off ~/.cargo/bin/cargo build --release -j 2
```

```bash
sudo install -m 755 ~/faceplate/target/release/faceplate /usr/local/bin/faceplate && sudo systemctl restart faceplate
```

Plexamp updates separately, with the `upgrade.sh` that comes in its folder.

## Removing it

```bash
sudo systemctl disable --now faceplate
```

```bash
sudo rm /etc/systemd/system/faceplate.service /usr/local/bin/faceplate /etc/sudoers.d/faceplate
```

To put the system's own start-up picture back (on Raspberry Pi OS it is called `pix`):

```bash
sudo plymouth-set-default-theme -R pix
```

Blue Dial's own settings are in `~/.config/faceplate`. Plexamp is untouched; remove its service and `~/plexamp` the same way if you want it gone. To bring the desktop back: `sudo systemctl set-default graphical.target`.

## Troubleshooting

**The screen stays dark or shows a console.** If it showed nothing before you installed Blue Dial either, see [Setting up the screen](#setting-up-the-screen). Otherwise check the desktop is off (`systemctl get-default` should say `multi-user.target`) and read Blue Dial's log:

```bash
journalctl -u faceplate -n 50
```

**It says it can't reach Plexamp.** Plexamp is not running or not signed in. Look at **Settings > Plex account**, or try **Settings > Restart Plexamp**.

**The meters do not follow the music, or a Bluetooth speaker connects but stays silent.** Plexamp is playing straight to a sound device and not through the Pi's sound server. Set its audio output to **Default** under **Settings > Plexamp settings**. If it already is, check that the `pipewire-alsa` package is installed (it is what sends "Default" through the sound server), then use **Settings > Restart Plexamp**.

**The tuner has few stations.** Stations are built from your library's genre and style tags and release years, so a library with sparse tags has a sparse dial. "More like this" radio from a song works best once your Plex server has finished its sonic analysis.

**Bluetooth drops out, or the Pi restarts under load.** Almost always the power supply. Check for under-voltage:

```bash
vcgencmd get_throttled
```

Anything other than `throttled=0x0` means the supply is not keeping up.

**It runs hot.** A Pi 5 bolted to the back of a screen has little airflow. The official Active Cooler fixes it.

## Developing

Blue Dial builds and runs on a desktop for development, pointed at a player on the network:

```bash
PLEXAMP_URL=http://raspberrypi.local:32500 PLEXAMP_SETTINGS_SSH=pi@raspberrypi.local cargo run
```

`PLEXAMP_SETTINGS_SSH` reads the server address and token from the player over SSH, so nothing is copied to your desktop. Other switches (a page to open on, taking a screenshot, demo data for pages that need hardware) are listed at the top of [src/main.rs](src/main.rs).

Be careful when testing against a player someone is listening to: starting a station or a radio from a second copy of the app replaces that player's queue.

```bash
cargo test --release
```

## License

Blue Dial is free software, released under the GNU General Public License, version 3. The full text is in [LICENSE](LICENSE).

The interface artwork, textures and static were generated for this project. The fonts are Fraunces and Atkinson Hyperlegible, each under the SIL Open Font License; their licences are in [ui/fonts](ui/fonts). Plex and Plexamp are trademarks of Plex, Inc.
