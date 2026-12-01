# Ufanet HomeKit Bridge in Rust

View cameras and control intercoms from your own Ufanet Smart Home account in Apple Home. The Rust services relay JPEG snapshots and low-delay HTTPS video with audio, publish existing Apple Home camera and lock accessories, and handle doorbell events. Optional FCM and SIP services carry microphone audio back to a supported entrance panel.

Start with the loopback media relay. The HomeKit services are migration tools for compatible Homebridge profiles. Fresh HomeKit pairing and a universal router installer are outside the current release.

## Run the camera relay

Use a Linux or macOS machine with current stable Rust, a C compiler and Python 3.9 or later for first-time account enrollment.

```sh
cargo build --locked --release --manifest-path media-rust/Cargo.toml
state="$HOME/.local/state/ufanet-bridge"
mkdir -p "$state"
chmod 700 "$state"
UFANET_SUPPORT="$state" python3 tools/session/ufanet.py login
```

Open the loopback URL printed by the enrollment helper, sign in with your Ufanet account and stop the helper once the session is saved. The helper uses your provider's normal phone verification. With `UFANET_SUPPORT` set, it writes `session.json` in that private directory.

```sh
media=./media-rust/target/release/ufanet-media
"$media" camera-map "$state"
```

Choose the 12-character camera reference from the output. Start the relay in one terminal and request a snapshot from another. Replace the example reference with yours in both terminals.

```sh
ref=012345abcdef
"$media" "$state" 45400 "$ref"
```

```sh
ref=012345abcdef
curl --fail --output snapshot.jpg \
  "http://127.0.0.1:45400/camera/$ref/snapshot.jpg"
```

The same endpoint prefix redirects `live.mp4` to the authorized low-delay stream and `live.m3u8` to HLS. Keep the relay on loopback. For a read-only check of your own lock reference, use `ufanet-media open "$state" INTERCOM_REF --dry-run`. The bridge reports command acknowledgement. It has no physical door-position sensor.

## Build the other services

| Service | Build from the repository root |
| --- | --- |
| Camera bridge | `sh camera-rust/build.sh native /tmp/ufanet-camera` |
| Lock bridge | `sh locks-rust/build.sh native /tmp/ufanet-locks` |
| FCM receiver | `cargo build --locked --release --manifest-path fcm-rust/Cargo.toml` |
| SIP talkback | `sh talkback-rust/build.sh native /tmp/ufanet-talkback` |
| Supervisor | `cargo build --locked --release --manifest-path supervisor-rust/Cargo.toml` |

The camera, lock and SIP scripts verify the pinned crate archives before applying local patches. Use `test` instead of `native OUTPUT` to run their tests. The other crates accept standard Cargo test commands. For camera streaming, supply FFmpeg with HTTPS certificate verification, H.264 copy, SRTP and AAC-ELD support and install a trusted CA bundle. For ARM64 musl, install the Rust target and supply the matching C toolchain for crates with native dependencies.

[Homebridge migration and optional talkback](docs/migration.md)

## License

The project's code is [MIT](LICENSE). See [third-party notices](THIRD_PARTY_NOTICES.md) for the HAP and SIP dependencies. This is an independent integration. It requires an authorized Ufanet account and access granted by the provider.
