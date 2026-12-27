# smsbridge

Forwards incoming SMS from a SIMCom A7670 to a JSON webhook. The Rust service listens for `+CMTI` in PDU mode and checks modem storage at startup and every minute.

## Storage and recovery

The bridge keeps SMS parts, retry timers and pending webhooks in RAM. It creates no database, lock file, temporary files or application logs on disk. The modem or SIM keeps the original SMS until the webhook returns HTTP 2xx. The bridge then re-reads each slot and checks that the PDU still matches before requesting deletion.

- After a restart, the bridge rescans both unread and already-read SMS and rebuilds the queue. The retry count and multipart timer start over. Recovery depends on the modem retaining the originals.
- During a prolonged outage the modem inbox can fill, which may prevent further reception. The bridge limits pending work to 2,048 segments and leaves excess messages on the modem for later scans.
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

To run against real hardware, stop other readers of the AT port, set the environment variables in [the sample configuration](deploy/smsbridge.env.example), then start `target/release/smsbridge`. The executable reads its environment directly. It does not load a dotenv file.

## Install on an Orange Pi

Use an ARM64 Linux binary for a 64-bit ARM system or ARMv7 hard-float for a compatible 32-bit system. To cross-compile with [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) and Zig installed, use a rustup toolchain.

```sh
rustup target add aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf
cargo zigbuild --release --locked --target aarch64-unknown-linux-musl --target armv7-unknown-linux-musleabihf
```

Copy `target/<target-triple>/release/smsbridge` and the `deploy/` directory to the board. The static Linux binary includes TLS support. A native build on the board works too.

For a first install on Debian or Armbian with systemd, run these commands from the directory containing `smsbridge` and `deploy/`. Create the service account once. It needs no home or writable data directory.

```sh
getent passwd smsbridge >/dev/null || sudo useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin smsbridge
sudo install -m 0755 smsbridge /usr/local/bin/smsbridge
sudo install -m 0644 deploy/smsbridge.service /etc/systemd/system/smsbridge.service
sudo install -m 0600 deploy/smsbridge.env.example /etc/smsbridge.env
sudoedit /etc/smsbridge.env
```

Fill in `SMSBRIDGE_WEBHOOK_URL` before starting. Use the final destination URL, preferably HTTPS. For plain HTTP, the bridge warns once on startup without printing the URL. The warning is visible in the foreground. The supplied systemd service discards it.

Set `SMSBRIDGE_SERIAL_PORT` to the AT interface, ideally via `/dev/serial/by-id/`. The default is `/dev/ttyUSB2` at 115200 baud. The service uses the `dialout` group. Check the device's group with `ls -l /dev/ttyUSB2` and adjust `SupplementaryGroups` if needed.

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now smsbridge.service
sudo systemctl status smsbridge.service
```

The [service](deploy/smsbridge.service) uses a read-only filesystem for ordinary files and discards stdout and stderr. It sets the core file limit to zero and disables swapping for the service on [cgroup v2](https://www.freedesktop.org/software/systemd/man/latest/systemd.resource-control.html#MemorySwapMax=). Linux may still write its own logs or filesystem metadata. To troubleshoot, stop the service and run the binary in a terminal with the same environment. Foreground logs omit message bodies, senders and webhook URLs.

### Upgrade from 0.1.0

Let the old service deliver its SQLite backlog before upgrading. Check that both `outbox` and `parts` are empty because that release could delete SMS from the modem before forwarding. Stop the old service, create the service account as above and replace the executable and unit. Keep the existing `/etc/smsbridge.env` and remove its obsolete `SMSBRIDGE_DATABASE` setting. Reload systemd and start the new unit. Version 0.2.0 ignores that setting and leaves any old database untouched.

## Webhook contract

Each SMS is a JSON POST with an `Idempotency-Key` header derived from the original PDUs. The key stays the same for the same set of segments across retries, restarts and scan order changes. The receiver should record that key and return a 2xx response after accepting the message. A lost response can cause another POST of the same payload. A restart partway through deleting a multipart message can leave a subset of segments that later produce a partial message with a different key. Redirects are disabled. Other failures retry after 5, 10, 20, 40, 80, 160 and then 300 seconds until accepted.

```json
{
  "date": "2026-12-25T12:34:56+00:00",
  "sender": "+15550102034",
  "content": "Code 123456",
  "partial": false
}
```

For multipart SMS, `multipart` replaces `partial`. The default timeout is five minutes from the first segment received. Missing segments appear in the text and metadata.

```json
{
  "date": "2026-12-25T12:34:56+00:00",
  "sender": "+15550102034",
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

The decoder supports GSM 7-bit and Unicode, including characters split across consecutive segments. Binary payloads use uppercase hex. An invalid service-center timestamp yields `null`. The bridge sends `{"health":"ok"}` when the modem is ready and then every five minutes while idle. Heartbeats have no idempotency key and are never queued. Set `SMSBRIDGE_HEALTH_INTERVAL_SECS=0` to disable them.

The serial reader continues during HTTP requests and reconnects after device loss. If a multipart reference is reused for different content in the same segment position, the earlier partial message is queued with missing-part markers. Manage WireGuard separately if the webhook requires a tunnel.
