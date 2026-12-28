# smsbridge

Forwards incoming SMS from one or more SIMCom A7670 modems to JSON webhooks. Run one process per modem, each with its own serial port, in-memory queue and delivery worker. The Rust service listens for `+CMTI` in PDU mode and checks modem storage at startup and every minute.

## Storage and recovery

The bridge keeps SMS parts, retry timers and pending webhooks in RAM. It creates no database, lock file, temporary files or application logs on disk. The modem or SIM keeps the original SMS until the webhook returns HTTP 2xx. The bridge then re-reads each slot and checks that the PDU still matches before requesting deletion.

- After a restart, the bridge rescans both unread and already-read SMS and rebuilds the queue. The retry count and multipart timer start over. Recovery depends on the modem retaining the originals.
- During a prolonged outage the modem inbox can fill, which may prevent further reception. The bridge limits pending work to 2,048 segments per modem and leaves excess messages on the modem for later scans.
- Keep a single reader on the AT port. Starting the bridge processes existing incoming messages. Only a complete, successfully decoded SMS-DELIVER is eligible for deletion.

## Run

Use the latest stable Rust release and a C compiler for TLS. The [toolchain file](rust-toolchain.toml) selects the stable channel. Run `rustup update stable` to update your local compiler.

If Homebrew’s standalone Rust comes first on your `PATH`, select Homebrew’s rustup tools for this shell with `export PATH="$(brew --prefix rustup)/bin:$PATH"`.

The [Linux E2E storage checks](tests/README.md#linux-storage-checks) need Linux 5.3 or newer and permission to trace child processes. Run these commands from the project root.

```sh
cargo test --locked
cargo build --release --locked
target/release/smsbridge --help
```

All tests run the compiled binary. [End-to-end scenarios](tests/README.md) pair JSON modem scripts with Insta snapshots of expected deliveries in `tests/testdata/`. They use a simulated serial port and a local HTTP server.

To run against real hardware, stop other readers of the AT port, set the environment variables in [the sample configuration](src/install/smsbridge.env.example), then start `target/release/smsbridge`. The executable reads its environment directly. It does not load a dotenv file.

## Install on an Orange Pi

Use an ARM64 Linux binary for a 64-bit ARM system or ARMv7 hard-float for a compatible 32-bit system. To cross-compile with [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) and Zig installed, use a rustup toolchain.

```sh
rustup target add aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf
cargo zigbuild --release --locked --target aarch64-unknown-linux-musl --target armv7-unknown-linux-musleabihf
```

Copy `target/<target-triple>/release/smsbridge` to the board. The static Linux binary includes TLS support, the [systemd unit](src/install/smsbridge.service) and [configuration template](src/install/smsbridge.env.example). A native build on the board works too.

On Debian or Armbian running systemd, install from the directory containing the binary. The installer checks for a running systemd manager and an executable `systemctl` before writing any files.

```sh
sudo ./smsbridge --install
sudoedit /etc/smsbridge.env
```

`--install` installs `/usr/local/bin/smsbridge` and `/etc/systemd/system/smsbridge.service`, creates a root-only `/etc/smsbridge.env` (mode `0600`) if missing, and reloads systemd. The unit uses [`DynamicUser=yes`](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html#DynamicUser=), so systemd provides the unprivileged `smsbridge` account. Installation is the only mode that writes files. It leaves the current service state unchanged.

For offline installation, set `DESTDIR` to the absolute path of a mounted Linux image that already contains systemd. The installer checks the image for the systemd executable and leaves the host service manager alone.

### Configure and start

systemd reads [`EnvironmentFile=/etc/smsbridge.env`](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html#EnvironmentFile=) each time it starts the bridge. Put one `NAME=value` per line without `export`. The installer leaves shell settings out of the file. Keep the webhook URL out of the public unit file and command line. The private file restricts access on disk, but the URL is still present in the process environment.

Set `SMSBRIDGE_WEBHOOK_URL` to the final endpoint, preferably HTTPS. For plain HTTP, the bridge warns once on startup without printing the URL. The warning is visible in the foreground. The supplied systemd service discards it.

Set `SMSBRIDGE_SERIAL_PORT` to the AT interface, ideally via `/dev/serial/by-id/`. The default is `/dev/ttyUSB2` at 115200 baud. The service uses the `dialout` group. Check the device's group with `ls -l /dev/ttyUSB2`. Use `sudo systemctl edit smsbridge.service` for local overrides such as `SupplementaryGroups`.

Set `SMSBRIDGE_RECEIVER` to the SIM's phone number or a stable label. The bridge uses this value as configured. If omitted for a single modem, SMS payloads include `"receiver": null`.

Check the destination and port before starting. The bridge processes SMS already on the modem and deletes each message after successful delivery.

```sh
sudo systemctl enable --now smsbridge.service
sudo systemctl status smsbridge.service
```

After editing the environment file, run `sudo systemctl restart smsbridge.service`. To upgrade, run `sudo ./smsbridge --install` with the new binary, then restart the service. Reinstalling replaces the executable and unit, preserves the private environment file and leaves systemd drop-ins intact.

The [service](src/install/smsbridge.service) uses a read-only filesystem for ordinary files and discards stdout and stderr. It sets the core file limit to zero and disables swapping for the service on [cgroup v2](https://www.freedesktop.org/software/systemd/man/latest/systemd.resource-control.html#MemorySwapMax=). Linux may still write its own logs or filesystem metadata. To troubleshoot, stop the service and run the binary in a terminal with the same environment. Foreground logs omit message bodies, senders, receivers and webhook URLs.

### Upgrade from 0.1.0

Let the old service deliver its SQLite backlog before upgrading. Check that both `outbox` and `parts` are empty because that release could delete SMS from the modem before forwarding. Stop the old service and remove the obsolete `SMSBRIDGE_DATABASE` setting from `/etc/smsbridge.env`. Run `sudo ./smsbridge --install` with the new binary and start the service. Version 0.2.0 ignores that setting and leaves any old database untouched.

## Webhook contract

Each SMS is a JSON POST. The `receiver` field identifies which SIM received it. The `Idempotency-Key` header combines the configured receiver and the original PDUs, so identical messages delivered to different receivers have distinct keys. The key stays the same across retries, restarts and changes in scan order or slot numbers. Leaving `SMSBRIDGE_RECEIVER` unset preserves the original PDU-only keys. Adding or changing it changes the keys for pending messages, so let the queue drain first.

The webhook should record that key and return a 2xx response after accepting the message. A lost response can cause another POST of the same payload. A restart partway through deleting a multipart message can leave a subset of segments that later produce a partial message with a different key. Redirects are disabled. Other failures retry after 5, 10, 20, 40, 80, 160 and then 300 seconds until accepted.

```json
{
  "date": "2026-12-25T12:34:56+00:00",
  "sender": "+15550102034",
  "receiver": "+12025550101",
  "content": "Code 123456",
  "partial": false
}
```

For multipart SMS, `multipart` replaces `partial`. The default timeout is five minutes from the first segment received. Missing segments appear in the text and metadata.

```json
{
  "date": "2026-12-25T12:34:56+00:00",
  "sender": "+15550102034",
  "receiver": "+12025550101",
  "content": "Hello <MISSING PART #2>",
  "multipart": {
    "reference": "42-2",
    "parts_count": 2,
    "received_parts": [1],
    "missing_parts": [2],
    "complete": false
  }
}
```

The decoder supports GSM 7-bit and Unicode, including characters split across consecutive segments. Binary payloads use uppercase hex. An invalid service-center timestamp yields `null`.

The bridge sends a heartbeat when the modem is ready and then every five minutes while idle. The payload is `{"health":"ok","receiver":"+12025550101"}` when configured and `{"health":"ok"}` otherwise. Heartbeats have no idempotency key and are never queued. Set `SMSBRIDGE_HEALTH_INTERVAL_SECS=0` to disable them.

The serial reader continues during HTTP requests and reconnects after device loss. If a multipart reference is reused for different content in the same segment position, the earlier partial message is queued with missing-part markers. Manage WireGuard separately if the webhook requires a tunnel.
