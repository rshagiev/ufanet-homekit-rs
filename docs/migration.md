# Migrate existing Apple Home accessories

The migration preserves existing HomeKit identities and accessory IDs. Use a copy of your own configuration to run the read-only checks, then stop the old bridges before starting the new ones. Store layouts, profiles and the Homebridge `persist` directory outside the repository. Keep the original Homebridge state for rollback.

## Cameras

The exporter expects a compatible Camera FFmpeg configuration, its accessory cache and the same HAP-NodeJS version as the existing bridge. The executable exposes two existing cameras and preserves their published layout. Select `MIC_REF:PORT` only for a camera that exposes a speaker. Use `0` for a video-only setup.

```sh
node camera-rust/export.cjs capture /path/to/camera-bridge/data /path/to/homebridge \
  "$HOME/.local/state/ufanet-bridge/camera-layout.json"
ufanet-camera check /path/to/camera-layout.json /path/to/persist
ufanet-camera serve /path/to/camera-layout.json /path/to/persist \
  192.168.50.10 51868 45400 45401 /path/to/ffmpeg 0
```

Replace the example IPv4 address with the bridge's private LAN address. The relay must use the matching `45400` loopback port. To pass call-history events, start it with `UFANET_RUST_RING` set to JSON containing a `port` matching the camera's bell port and a `cameras` map from provider camera numbers to camera references. Use the values from `ufanet-media camera-map`. The two HAP services use DNS-SD. Check a fresh camera frame in Apple Home after the change.

Update the camera bridge and media relay together. The camera bridge first tries the continuous HTTPS MP4 feed. If the process fails or produces no media within six seconds, it tries HLS once before sending the first SRTP media packet. The log shows `FFmpeg started: live MP4` or `HLS fallback`. Compare the timestamp in a moving camera frame with a clock when judging delay. Time to the first packet measures startup, while old frames can arrive in a healthy session. When checking lock feedback in Apple Home, compare the panel beep and the command acknowledgement separately.

## Locks and process supervision

Export the lock layout from your own Homebridge package and state.

```sh
node locks-rust/export.cjs /path/to/homebridge /path/to/lock-bridge/data /private/path/locks.json
ufanet-locks check /private/path/locks.json /path/to/lock-bridge/data/persist
```

The check accepts a matching export for a bridge with two lock accessories and a mapping from accessory IDs to your own intercom references. `ufanet-locks serve LAYOUT PERSIST LAN_IP` uses TCP 51869. The existing supervisor also expects the former two-camera layout, paths under `/ufanet` and `/var/lib/ufanet`, and the same lock mapping. It was designed for the Keenetic chroot. You can run the camera and media services independently on a compatible Linux or macOS host. The fixture generator creates only synthetic test pairings and is independent of your home.

## Optional talkback

The supervisor connects the FCM receiver to the media relay on loopback. A fresh SIP push can notify Apple Home as soon as it arrives for the panel in the FCM profile. The call-history poll still runs every ten seconds and serves as a fallback. The relay matches push and history events by panel and call time. Update the supervisor, FCM receiver and media relay together to enable the fast path.

The FCM service reads existing, authorized push registration profiles. It does not enroll new push registrations. Each configured panel needs its own matching profile. The FCM process verifies incoming offers, routes them according to the panel reference and launches the SIP engine when Apple Home sends microphone audio. Test a real call before relying on talkback. Camera video and ingress audio can run without this feature.
