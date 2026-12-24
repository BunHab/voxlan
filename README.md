<img src="assets/logo.svg" width="96" alt="">

# voxlan

Use your phone as a wireless mic and camera for your Windows PC or Mac over your local network.

## Pairing

1. Open voxlan on both devices, on the same Wi-Fi.
2. If both show the same code, press **It matches** on both. Next time they connect by themselves.

<p>
  <img src="docs/phone-pairing.png" width="260" alt="The phone showing a pairing code">
  <img src="docs/computer-pairing.png" width="400" alt="The computer showing the same code">
</p>

3. Press **Add microphone** on the computer once, then pick **voxlan** as the mic in Discord, Zoom or OBS.

<p>
  <img src="docs/phone-live.png" width="260" alt="The phone while its microphone is live">
  <img src="docs/computer-live.png" width="400" alt="The computer receiving the phone">
</p>

If you're too quiet, turn up **Mic boost**. If there's a fan or traffic behind you, turn on **Noise cancelling**. Both work from either device.

To hear yourself live, put on headphones and press **Test audio** on the computer. Other apps hear nothing meanwhile, unless you change that in the settings.

Once it's live you can turn the phone's screen off, and the mic keeps going.

Closing or minimizing voxlan leaves it running. To stop it, use **Quit** in the tray or menu bar, or in the notification on Android.

The Android app also quits after 30 seconds without a computer. You can pick a longer time, or never, in its settings.

For the camera, tap **Camera** on the phone, press **Copy link for OBS** on the computer and paste it into a Browser source. If the picture lags, pick a lower **Video quality** on either device. It films at 30, 60 or 120 frames per second, as far as the camera can.

If they don't find each other, type the computer's address into the phone, and check that the firewall allows voxlan on private networks.

## Building

You need [Rust](https://rustup.rs). On the computer you're sitting at:

```sh
git clone https://github.com/BunHab/voxlan
cd voxlan
cargo run --release
```

The packaged builds use Rune's command line tool. `scripts/small.sh <target>` in front of any of them makes a smaller one, with nightly Rust:

```sh
cargo install --locked --git https://github.com/anomalyco/rune --rev 080b6271e3f0d3e15b2d7c0a718265217a6a8084 rune-cli
```

**Windows**, gives `target/release/voxlan.exe`:

```sh
cargo build --release
```

**Mac**, gives a zipped app in `target/bundle`:

```sh
rune bundle --sign-identity -
```

**Android**, needs the Android SDK and NDK, a JDK and `kotlinc`:

```sh
rustup target add aarch64-linux-android
rune android build --release   # makes the apk
rune android run --release     # or installs it on a plugged-in phone
```

**iPhone**, needs a Mac with Xcode. The `.ipa` comes out unsigned, so sign it with your own Apple ID (Sideloadly and AltStore can do that):

```sh
rustup target add aarch64-apple-ios
git clone https://github.com/anomalyco/rune ../rune
git -C ../rune checkout 080b6271e3f0d3e15b2d7c0a718265217a6a8084
bash ../rune/scripts/ios-app --manifest-path "$PWD/Cargo.toml" --bin voxlan \
  --target device --release --no-sign \
  --info-plist ios/Info.plist --icon assets/icon-ios.png --ipa-out voxlan.ipa
```

## Credits

Built with [Rune](https://github.com/anomalyco/rune) by Anomaly. Noise cancelling is [nnnoiseless](https://github.com/jneem/nnnoiseless), from Xiph's RNNoise. The Windows microphone is [UnitraMic](https://github.com/unitra-ai/Unitra.Mic.Driver), and it's called Unitra Virtual Audio Cable in Device Manager if you want to remove it.
