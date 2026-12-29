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

All tests run the compiled binary. [End-to-end scenarios](tests/README.md) pair JSON event scripts with Insta snapshots in `tests/testdata/`. Each event records its result, including CLI prompts, modem commands and replies, and webhook payloads. The [USB discovery scenario](tests/testdata/usb-discovery.input.json) exercises registration through delivery and removal with simulated hardware.

For a foreground run without systemd, stop other readers of the AT port, set `SMSBRIDGE_WEBHOOK_URL` and `SMSBRIDGE_SERIAL_PORT`, then start `target/release/smsbridge`. Run `smsbridge --help` for all environment variables. With no arguments the executable reads its environment directly.

## Install on an Orange Pi

Use an ARM64 Linux binary for a 64-bit ARM system or ARMv7 hard-float for a compatible 32-bit system. To cross-compile with [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) and Zig installed, use a rustup toolchain.

```sh
rustup target add aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf
cargo zigbuild --release --locked --target aarch64-unknown-linux-musl --target armv7-unknown-linux-musleabihf
```

Copy `target/<target-triple>/release/smsbridge` to the board. The static Linux binary includes TLS support, the [systemd units](src/install/smsbridge.service.in) and [configuration template](src/install/smsbridge.toml.example). A native build on the board works too.

On Debian or Armbian running systemd, install from the directory containing the binary. The installer checks for a running systemd manager and an executable `systemctl` before writing any files.

```sh
sudo ./smsbridge --install
```

`--install` installs `/usr/local/bin/smsbridge`, writes `smsbridge.service` and `smsbridge@.service` under `/etc/systemd/system/`, creates a root-only `/etc/smsbridge.toml` (mode `0600`) if missing, and reloads systemd. Both units use [`DynamicUser=yes`](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html#DynamicUser=) to run under unprivileged accounts. Installation leaves existing services running. Only explicit administration commands (`--install`, `device add` and `device remove`) write files. Forwarding and listing keep no application state on disk.

For offline installation, set `DESTDIR` to the absolute path of a mounted Linux image that already contains systemd. The installer checks the image for the systemd executable and leaves the host service manager alone.

### Register modems

Use `smsbridge device add NAME` once per modem. Choose a short name without personal information. Names can contain up to 21 letters, digits, hyphens or underscores and must start with a letter or digit.

If migrating from the standalone service, run `sudo systemctl stop smsbridge.service && sudo systemctl disable smsbridge.service` before reusing its port. **Registration starts forwarding existing messages immediately.** Check that the port, SIM and webhook belong together. The bridge deletes each SMS on the modem after successful delivery.

```sh
sudo smsbridge device add modem1
sudo smsbridge device add modem2
sudo smsbridge device list
```

Choose a number from the list of eligible USB modems, even if there’s only one. Press Enter or type `q` to cancel without saving. Enter a unique receiver (the SIM’s phone number or a label) and the webhook URL at the hidden prompts. Multiple modems can use the same webhook.

Discovery checks USB interfaces labelled for AT commands and known modem layouts (`1e0e:9011`, `1e0e:9001` and `2c7c:0125`). It skips assigned modems and checks for a ready SIM, PDU mode, supported SMS storage and incoming message notifications. These checks leave modem settings and stored messages untouched.

The picker only lists modems with a unique USB serial number and a working `/dev/serial/by-id/` link to an eligible AT port. It saves the exact path you select so USB port renumbering won’t change the registration. If your modem has no unique ID, specify its AT port explicitly with `sudo smsbridge device add modem1 --port /dev/ttyUSB1`.

`device add` writes a `[devices.NAME]` section to `/etc/smsbridge.toml`, enables [`smsbridge@NAME.service`](https://www.freedesktop.org/software/systemd/man/latest/systemd.unit.html#Specifiers) at boot and starts it immediately. It checks for duplicate names, ports and receivers, including aliases for connected ports. If the service fails to start, the registration stays in the file. After correcting the problem, run `sudo systemctl enable --now smsbridge@modem1.service`.

`device list` shows the named registrations, their ports and the service states reported by systemd. An active service may still be waiting for its modem to reconnect.

`device remove` stops and disables the selected service before removing its section. Other modems keep running.

```sh
sudo smsbridge device remove modem2
```

#### Scripted registration

Offline and non-interactive registration require an explicit port. Supply `--port` and `--receiver` or set `SMSBRIDGE_SERIAL_PORT` and `SMSBRIDGE_RECEIVER` in the command's environment. Flags take precedence. Pass the URL through standard input or set `SMSBRIDGE_WEBHOOK_URL` in the command's environment. Keep secrets out of shell history. This example uses a label and assumes the URL is already stored in a shell variable.

```sh
printf '%s\n' "$SMSBRIDGE_WEBHOOK_URL" | sudo smsbridge device add modem3 --port /dev/ttyUSB6 --receiver office
```

For offline provisioning, set `DESTDIR` to the same installed image as for `--install`. The device commands edit only the image’s `/etc/smsbridge.toml`. Enable the desired instances after boot. The host's systemd is never contacted.

### Configuration

All installed modems share **`/etc/smsbridge.toml`**. This plaintext file contains webhook URLs and receivers. Keep it owned by root with mode `0600`. An installation with two registered modems might look like this.

```toml
[devices.modem1]
port = "/dev/serial/by-id/usb-SIMCom_A7670_001-if02-port0"
receiver = "office"
webhook_url = "https://example.invalid/sms"

[devices.modem2]
port = "/dev/serial/by-id/usb-SIMCom_A7670_002-if02-port0"
receiver = "home"
webhook_url = "https://example.invalid/sms"
health_interval_secs = 0
```

Each section accepts `baud_rate` (default `115200`), `multipart_timeout_secs` (default `300`) and `health_interval_secs` (default `300`, set to `0` to disable). Use the final HTTPS webhook endpoint. Plain HTTP triggers a startup warning without printing the URL. The supplied service discards the warning.

Edit with `sudoedit /etc/smsbridge.toml`, then restart just the affected instance with `sudo systemctl restart smsbridge@modem1.service`. If you add a section manually, enable and start that instance with `sudo systemctl enable --now smsbridge@modem1.service`. Keep one reader per AT port.

Each instance runs under its own account. At startup, systemd opens the shared file as [standard input](https://man7.org/linux/man-pages/man5/systemd.exec.5.html#LOGGING_AND_STANDARD_INPUT/OUTPUT). The process reads the file, keeps its own settings and closes the descriptor before opening the modem. The service command line and environment contain no receivers or webhook URLs. The service uses the `dialout` group. Check the port’s group with `ls -l /dev/ttyUSB1` and use `sudo systemctl edit smsbridge@modem1.service` for local overrides.

The optional standalone `smsbridge.service` reads a `[standalone]` section in the same file. It requires both `port` and `webhook_url`. Omitting `receiver` produces `"receiver": null`. This service is managed separately from the named devices. Start it with `sudo systemctl enable --now smsbridge.service`.

### Upgrades and storage

If an older installation relied on the default serial port, set `port` in `[standalone]` or `SMSBRIDGE_SERIAL_PORT` in the legacy environment file before upgrading. Run `sudo ./smsbridge --install` with the new binary, then restart each active instance. Reinstalling replaces the executable and units, preserves existing TOML settings and leaves systemd drop-ins intact.

If `/etc/smsbridge.toml` is absent, the installer imports the old private `/etc/smsbridge.env` and `/etc/smsbridge/NAME.env` files. It accepts the previous single-line settings and stops before replacing the units if migration fails. Once the TOML file exists, the old files are ignored. They still contain credentials, so remove them after verifying the upgrade.

The [service](src/install/smsbridge.service.in) uses a read-only filesystem for ordinary files and discards stdout and stderr. It sets the core file limit to zero and disables swapping for the service on [cgroup v2](https://www.freedesktop.org/software/systemd/man/latest/systemd.resource-control.html#MemorySwapMax=). Linux may still write its own logs or filesystem metadata. To troubleshoot a named modem, stop its service and run `sudo cat /etc/smsbridge.toml | smsbridge run modem1` as a user with serial port access. Foreground logs omit message bodies, senders, receivers and webhook URLs.

### Upgrade from 0.1.0

Let the old service deliver its SQLite backlog before upgrading. Check that both `outbox` and `parts` are empty because that release could delete SMS from the modem before forwarding. Stop the old service and remove the obsolete `SMSBRIDGE_DATABASE` setting from `/etc/smsbridge.env`. Run `sudo ./smsbridge --install` with the new binary and start the service. Version 0.2.0 ignores that setting and leaves any old database untouched.

## Webhook contract

Each SMS is a JSON POST. The `receiver` field identifies which SIM received it. The `Idempotency-Key` header combines the configured receiver and the original PDUs, so identical messages delivered to different receivers have distinct keys. The key stays the same across retries, restarts and changes in scan order or slot numbers. Leaving `receiver` unset in the standalone configuration preserves the original PDU-only keys. Adding or changing it changes the keys for pending messages, so let the queue drain first.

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
