<img src="assets/logo.svg" width="96" alt="">

# voxlan

Use your phone as a wireless mic and camera for your Windows PC, Mac or Linux computer, over your local network or a USB cable.

## Download

Get it on both your phone and your computer:

- [Windows](https://github.com/BunHab/voxlan/releases/latest/download/voxlan.exe)
- [Mac](https://github.com/BunHab/voxlan/releases/latest/download/voxlan-mac.zip) with Apple silicon. It isn't notarized, so allow it under System Settings > Privacy & Security the first time.
- Linux: [.deb](https://github.com/BunHab/voxlan/releases/latest/download/voxlan-linux.deb) or [AppImage](https://github.com/BunHab/voxlan/releases/latest/download/voxlan-linux.AppImage)
- [Android](https://github.com/BunHab/voxlan/releases/latest/download/voxlan.apk)
- [iPhone](https://github.com/BunHab/voxlan/releases/latest/download/voxlan-unsigned.ipa), which you have to sign with your own Apple ID (Sideloadly and AltStore can do that)

When there's a newer version, **Update** shows up at the top of the computer's window. It downloads it and starts it again by itself. On the phone, **Get** downloads the new one for you to install.

## Pairing

1. Open voxlan on both devices, on the same Wi-Fi.
2. If both show the same code, press **It matches** on both. Next time they connect by themselves.

<p>
  <img src="docs/phone-pairing.png" width="260" alt="The phone showing a pairing code">
  <img src="docs/computer-pairing.png" width="400" alt="The computer showing the same code">
</p>

3. Press **Add microphone** on the computer once (Linux does it by itself), then pick **voxlan** as the mic in Discord, Zoom or OBS.

<p>
  <img src="docs/phone-live.png" width="260" alt="The phone while its microphone is live">
  <img src="docs/computer-live.png" width="400" alt="The computer receiving the phone">
</p>

If you're too quiet, turn up **Mic boost**. If you move around, turn on **Automatic volume**. If there's a fan or traffic behind you, turn on **Noise cancelling**. All of them work from either device.

To hear yourself live, put on headphones and press **Test audio** on the computer. Other apps hear nothing meanwhile, unless you change that in the settings.

Once it's live you can turn the phone's screen off, and the mic keeps going. The computer shows the phone's battery, and tells you when it's down to 15%.

Closing or minimizing voxlan leaves it running. To stop it, use **Quit** in the tray or menu bar, or in the notification on Android.

In the computer's settings you can also set a shortcut that mutes the phone, and have voxlan start with the computer.

The Android app also quits after 30 seconds without a computer. You can pick a longer time, or never, in its settings.

## Camera

Tap **Start camera** on the phone, then press **Add webcam** on the computer once and pick **voxlan** as the camera in other apps. On Linux that needs the `v4l2loopback-dkms` package. On a Mac there's no webcam yet, so press **Copy link for OBS** and paste it into a Browser source.

<p>
  <img src="docs/phone-camera.png" width="260" alt="Video quality, frame rate and zoom on the phone">
  <img src="docs/phone-look.png" width="260" alt="Brightness, focus, white balance and effects on the phone">
</p>

Either device can change the quality, frame rate, zoom, brightness, focus, white balance and effects, as far as the phone's camera can. If the picture lags, pick a lower **Video quality**.

## USB

For when the Wi-Fi is slow or keeps devices apart. Android only:

1. Turn on **Phones on a USB cable** in the computer's settings. It uses Google's `adb`, and downloads it if you don't have it.
2. Turn on **USB debugging** in the phone's developer options, plug it in and allow the computer.

The phone switches to the cable by itself.

## Trouble connecting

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

**Linux**, gives a `.deb` or an AppImage in `target/bundle`. The AppImage needs [appimagetool](https://github.com/AppImage/appimagetool):

```sh
rune bundle --format deb
rune bundle --format appimage --appimagetool path/to/appimagetool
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
