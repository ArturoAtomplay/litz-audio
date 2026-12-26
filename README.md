<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/banner-dark.svg">
  <img alt="Litz Audio" src="docs/images/banner-light.svg" width="100%">
</picture>

English | [Español](README.es.md)

Litz turns an Android phone into a microphone for a Linux or Windows PC, and lets you listen either way: the computer's sound on the phone, or the phone's sound on the computer, calls included. Everything goes over your local network, or a USB cable if you prefer.

On the computer it's a small background service called `litzd`. The phone app finds it and connects.

<table align="center">
  <tr>
    <th>Home</th>
    <th>Listening to the phone</th>
    <th>Settings</th>
  </tr>
  <tr>
    <td><img src="fastlane/metadata/android/en-US/images/phoneScreenshots/home.png" width="260" alt="Home screen with the microphone on and the computer playing on the phone"></td>
    <td><img src="fastlane/metadata/android/en-US/images/phoneScreenshots/listen-phone.png" width="260" alt="Listen set to Phone, with the output on the computer and the option to mute the phone"></td>
    <td><img src="fastlane/metadata/android/en-US/images/phoneScreenshots/settings.png" width="260" alt="Settings with RNNoise noise suppression and voice processing"></td>
  </tr>
</table>

<p align="center">
  <img src="docs/images/notification.png" width="520" alt="The computer's player in the phone's notifications, with previous, pause, next, mute and stop"><br>
  <sub>While you listen to the computer, its player shows up in the phone's notifications.</sub>
</p>

Litz is still young and you'll probably hit bugs, more so on Windows. If you do, please [open an issue](https://github.com/ArturoAtomplay/litz-audio/issues).

## Install

### Linux

You need PipeWire 1.0 or newer, or PulseAudio.

```sh
curl -fsSL https://github.com/ArturoAtomplay/litz-audio/releases/latest/download/install.sh | sh
```

The script installs Litz into `~/.local` and starts it when you log in. It doesn't need root.

If you'd rather use a package, there are `.deb` and `.rpm` files on the [releases page](https://github.com/ArturoAtomplay/litz-audio/releases). After installing one, start the service once:

```sh
systemctl --user enable --now litzd
```

On NixOS, the flake in this repo has a module: `services.litz-audio.enable = true`.

### Windows

Run the installer from the [releases page](https://github.com/ArturoAtomplay/litz-audio/releases). To use the phone as a microphone you also need [VB-CABLE](https://vb-audio.com/Cable/). Listening works without it, in either direction.

### Android

Install the APK from the [releases page](https://github.com/ArturoAtomplay/litz-audio/releases). Listening to the phone needs Android 13 or newer; everything else works from Android 6.

## Usage

1. Put the phone and the computer on the same network.
2. Open Litz on the phone and tap your computer.
3. Click Allow on the computer.

Both screens show the same six-digit code while pairing. Only allow it if they match. After the first time, the phone reconnects by itself.

In Discord, Zoom or whatever you call with, pick **Litz Microphone** (Linux) or **CABLE Output** (Windows) as the microphone.

If the phone doesn't see the computer, try **Pair by IP address**, and check that your firewall lets through UDP port 47165 and mDNS (UDP 5353). USB tethering works too. More help is in [Troubleshooting](docs/troubleshooting.md).

With the microphone on, the PC also hears whatever comes out of the phone's speaker. Headphones fix that. Without them, the **Calls and meetings** recording mode in Settings uses the phone's echo cancellation if it has one, which makes Android treat your voice like a phone call.

To see or remove paired phones from the computer, run `litzd devices` or `litzd forget NAME` (`litzd forget --all` removes every phone).

There is no Litz window on the computer, on Linux or Windows. `litzd` runs in the background, and the only thing that appears there is the pairing prompt from step 3. Everything you use day to day — the microphone, Listen, outputs, mute and audio settings — is in the phone app, so the controls are the same whichever OS the computer runs.

### Listening

Turn on **Listen** and choose which way.

- **Computer**: the phone plays what the computer plays, from the output you pick. The computer's player, whether Spotify, a browser or anything else with media controls, shows up in the phone's notifications, so you can pause or skip from there. **Mute the computer while listening** leaves only the phone playing; Litz unmutes the computer when you stop.
- **Phone**: the computer plays everything the phone plays, calls included, on the output you pick. Alarms, ringtones and notifications stay on the phone. **Mute the phone while listening** leaves only the computer playing.

Litz captures the phone's sound through the phone's own wireless debugging, so it needs a one-time setup, no computer or cable required:

1. Turn on the developer options: in About phone, tap Build number seven times.
2. In Litz, choose **Phone** under Listen and tap **Pair**. Litz opens the developer options and shows a notification.
3. Turn on **Wireless debugging**, tap **Pair device with pairing code** and type the code into Litz's notification.

From then on Litz turns wireless debugging on while you listen to the phone and leaves it as it was when you stop. To undo the setup, remove Litz from the paired devices in Wireless debugging.

## Building

You need Rust (the version is pinned in `rust-toolchain.toml`). On Linux you also need the PipeWire and PulseAudio headers, `pkg-config` and `libclang`. With Nix, `nix develop` gives you all of it.

```sh
packaging/fetch-model.sh target/model    # DeepFilterNet model, for tests
export LITZ_DATA_DIR=$PWD/target/model   # nix develop sets this for you
cargo build --release -p litzd
cargo test -p litz-core -p litzd
```

The Android app lives in `android/`. It needs JDK 17, the Android SDK and NDK, and `cargo-ndk`. `nix develop .#android` sets them up.

```sh
android/gradlew -p android :app:assembleFossDebug   # no ads, no proprietary libraries
android/gradlew -p android :app:assemblePlayDebug   # Google Play version, shows Google test ads
```

## Support

I work on Litz in my spare time. If it's useful to you, you can buy me a coffee on [Ko-fi](https://ko-fi.com/arturoatomplay). The money goes to phones for testing. Bug reports and results from your device help just as much.

## License

GPL-3.0-or-later, with an extra permission to link the Google Mobile Ads SDK in the Google Play version. See [LICENSE](LICENSE), [LICENSE-EXCEPTION](LICENSE-EXCEPTION) and [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES).

Also: [privacy policy](PRIVACY.md), [reporting a vulnerability](SECURITY.md), [contributing](CONTRIBUTING.md).

### Optional FastEnhancer noise suppression

Build the desktop daemon with `cargo build --locked -p litzd --features fastenhancer`.
Install a trusted CPU ONNX Runtime 1.24+ library and set `ORT_DYLIB_PATH` to its
absolute path. Run `packaging/fetch-fastenhancer-models.sh DIR` and set
`LITZ_DATA_DIR=DIR` before starting the daemon (the directory can also contain
the optional DeepFilterNet model). The phone offers only the installed modes:
Nano, Base and Small (the upstream Mini export, identical to Small v1.2.0).
Model hashes are checked at initialization; missing model/runtime files hide the mode.
If a present model or runtime fails to initialize, an existing microphone
configuration continues in bypass and retries automatically; an explicit
selection of an unusable model is rejected.
No models or shared libraries are downloaded at runtime. Existing RNNoise and
DeepFilterNet modes remain available. FastEnhancer is not enabled in standard
release builds yet. It runs on the desktop only; the phone receives no model files.
The adapter adds 1,024 samples (21.33 ms). With Litz’s 240-sample limiter,
processing delay is 26.33 ms; enabling input sensitivity adds 20 ms of gate
lookahead (46.33 ms total), excluding transport and audio device latency. Protocol v3 is required on both phone and desktop;
older peers cannot decode the new suppression enum, so upgrade both together.
