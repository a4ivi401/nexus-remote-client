# Nexus Remote

A free, open-source remote desktop in the spirit of AnyDesk, built to be self-hosted. Written in Rust.

> **Status: v0.3 rewrite, milestone M4.**
> - **LAN:** direct connections, no internet and no server needed.
> - **Internet:** connect by 9-digit ID through your own [nexus-remote-server](https://github.com/a4ivi401/nexus-remote-server). Peers try a direct path with NAT hole punching first and fall back to the end-to-end-encrypted relay.

## Features (M1)

- **Remote control:** screen streamed as H.264 (OpenH264, built in) over QUIC; mouse and keyboard injected on the host. Keys are sent by physical position, so the host's keyboard layout applies.
- **LAN without internet:** other computers running Nexus show up automatically (mDNS), or you connect by IP address. No server involved.
- **Wake-on-LAN:** the address book remembers a host's MAC address after the first session.
  - On the same network: **Wake** in the app, or `nexus wake <name|MAC>`.
  - From anywhere: pick **via…** — another of your computers in the target's network — and it sends the wake-up packet from inside that network. The internet server can't do this, it isn't on your LAN. After the wake-up, Nexus watches for the computer to come online and tells you.
  - The relay computer must trust your device with the **wake** permission (*Security → Trusted devices*). Wake-only trust needs no screen access and no prompt, and wake requests are rate-limited and logged.
- **Security:**
  - Each device has an Ed25519 key, and both sides authenticate the QUIC/TLS 1.3 connection with their keys.
  - The one-time code is verified with **SPAKE2 bound to the TLS session**. A man-in-the-middle, including a malicious server, cannot pass verification, and an attacker gets exactly one guess per attempt.
  - The code is single-use and rotates after each successful login.
  - After 5 wrong codes the host locks out with exponential backoff.
  - The host user must click **Allow** for every session, and can grant view-only access.
  - While someone is connected, a red "is connected to this computer" banner stays on top with a **Disconnect** button.
  - Hosts already saved in the address book are **pinned** by key.
  - **Unattended access:** set a permanent password (`nexus password` or *Security* in the app). It is checked with **OPAQUE** bound to the TLS session; the host stores only a cryptographic record, never the password. Minimum 10 characters, with the same lockout as codes.
  - **Trusted devices:** tick *Remember this device* when allowing a connection, and that device can connect without a code. Per device you choose: ask me first, allow control, and also require the password (two-factor: key + password). Remove a device at any time.
  - **Keys in the OS key store:** the device key and the password record live in the macOS Keychain or Windows Credential Manager, not in plain files (`NEXUS_KEYSTORE=file` forces owner-only files, e.g. for unsigned dev builds).
  - **Activity log:** failed logins, lockouts, sessions and trust changes are recorded locally (`nexus log`, or *Security → Recent activity*).

Protocol specification: [nexus-protocol/PROTOCOL.md](https://github.com/a4ivi401/nexus-protocol/blob/master/PROTOCOL.md).

## Usage

```bash
nexus                 # desktop app
nexus server example.com [--key <hex>] [--token <t>]   # use a rendezvous server
nexus password [--clear]   # set/remove the unattended-access password (prompts)
nexus unattended on|off [--view-only]   # allow password logins without asking
nexus trusted [--remove <fingerprint>]   # list/remove trusted devices
nexus log [N]              # recent connection activity
nexus host            # headless host: prints ID/address + one-time code, asks y/N per connection
nexus id              # this device's key fingerprint and addresses
nexus wake <MAC|name> [--via <name>] [--wait]   # Wake-on-LAN, here or through another computer
```

Default port: **UDP 7710**. Allow it in the host's firewall; it is only needed for LAN and direct connections.

### Connecting over the internet
1. Run [nexus-server](https://github.com/a4ivi401/nexus-remote-server) on a machine with a public IP, with UDP 7700 and 7701 open.
2. On both computers, open **Server**, enter its address and click **Save & connect**. Each computer shows its **ID**.
3. Enter the other computer's ID and one-time code, then **Connect**. The session bar shows whether the path is **direct** or **via relay**.

The server's key is pinned on first connect, or you can paste it from the server log. The server never sees session content and cannot log in to your computer.

### Host permissions

| OS | What to grant |
|---|---|
| macOS | System Settings → Privacy & Security → **Screen Recording** and **Accessibility** for `nexus` (or for the terminal it is started from) |
| Windows | Nothing extra for normal apps. Controlling elevated (admin) windows, UAC prompts and the login screen needs the system service (planned for M5). |

## Building

Requires Rust 1.85+ and a C compiler (OpenH264 is compiled from source). The protocol crate is expected at `../nexus-protocol`:

```bash
git clone https://github.com/a4ivi401/nexus-protocol ../nexus-protocol
cargo build --release -p nexus
cargo test --workspace
cargo run --release -p nexus-core --example loopback   # real-screen smoke test
cargo run --release -p nexus-core --example keychain   # OS key store round trip
```

Running two instances on one machine: `NEXUS_HOME=/tmp/nexus2 cargo run -p nexus`. The second instance picks a free port automatically.

## Layout

```
crates/nexus-core      identity, TLS/QUIC node, host & viewer sessions, mDNS, WoL
crates/nexus-capture   screen capture (ScreenCaptureKit / DXGI via xcap), test pattern
crates/nexus-codec     H.264 encode/decode, HiDPI box downscaling
crates/nexus-input     input injection (CGEvent / SendInput), HID keymap
app/                   `nexus` binary: egui UI + CLI
```

## Roadmap

- M5: clipboard, adaptive bitrate, hardware codecs, Windows service (UAC / login screen), signed installers

License: MIT OR Apache-2.0
