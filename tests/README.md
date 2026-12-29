# End-to-end tests

Run `cargo test --locked` to exercise the compiled `smsbridge` binary. The [scenario runner](e2e.rs) sets up a simulated modem, runs any scripted events and answers webhook requests. The numbered snapshot includes the full exchange, from initialization through the bridge’s final verification and deletion commands.

Start with these examples.

| Scenario                                                                                                             | What to review                                                                                                                         |
| -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| [SMS delivery](testdata/gsm-padding.input.json) · [transcript](testdata/gsm-padding.output.snap)                     | Initialize a modem, read one SMS, deliver it and verify the slot before deleting it.                                                   |
| [Two devices](testdata/multiple-devices.input.json) · [transcript](testdata/multiple-devices.output.snap)            | Hold one modem's webhook response while the other forwards the same SMS independently.                                                 |
| [Registration](testdata/registered-forwarding.input.json) · [transcript](testdata/registered-forwarding.output.snap) | Install in a temporary image, answer hidden prompts, run a service from the saved TOML, then remove it.                                |
| [Offline devices](testdata/offline-devices.input.json) · [transcript](testdata/offline-devices.output.snap)          | Install, check a missing port, register two devices, reinstall and remove one device.                                                  |
| [USB discovery](testdata/usb-discovery.input.json) · [transcript](testdata/usb-discovery.output.snap)                | Select one of two USB modems, start forwarding on the chosen port, check the list, cancel another registration and remove the service. |

The runner uses a separate pseudo-terminal for each modem and one loopback HTTP server per scenario. Each bridge runs in an empty, read-only working directory. The [CLI tests](cli.rs) separately check invariants such as invalid UTF-8 handling, secret-free diagnostics, file permissions and concurrent configuration edits. These checks cannot be accepted by updating snapshots.

## Linux storage checks

On Linux, the [storage-audit crate](storage-audit/) uses `ptrace` to check forwarding, restarts, device listings and CLI failures. It follows threads and child processes, keeps the audit in memory and checks write destinations through `/proc`. It never reads write buffers or creates trace files. Both Linux CI jobs run these checks. On macOS the tests run the bridge directly.

Linux tests require kernel 5.3 or newer, a mounted `/proc` and permission to trace child processes. A missing or blocked tracer fails the tests. No external tracing tool is required. Cargo includes the crate only as a development dependency. A normal `cargo build --release --locked` builds just the bridge and its runtime dependencies.

The check rejects writable file opens, file and metadata changes, and shared writable file mappings. Even failed attempts and temporary files removed before exit count. The simulated serial port, sockets, pipes, event counters and `/dev/null` remain usable. A [CLI test](cli.rs) redirects a startup error to a read-only file and verifies that the failed write is detected.

This checks the system calls exercised during the suite. It cannot measure unrelated OS writes or prevent storage access in production.

## Linux installer and device checks

The [installation tests](install.rs) run the compiled binary with `--install` and `DESTDIR` set to a temporary image containing a stub systemd executable. This stages the installation without root privileges or a call to the host's systemd. Successful installation, registration and removal intentionally write files and run outside the storage audit. The storage audit verifies that images with a missing or non-executable systemd, or a symlink to a host executable, are rejected before any write. The tests check that both systemd units read one private `/etc/smsbridge.toml` file. A fresh install uses the bundled template even when environment files are present. Reinstallation preserves valid TOML and rejects invalid or unsafe files before replacing the units. The [CLI tests](cli.rs) pass the same TOML file to two processes and check that each opens its own simulated port under the storage audit.

The [offline scenario](testdata/offline-devices.input.json) checks registration, sorted listings and removal. The runner audits the missing-port failure, compares the configuration byte for byte across reinstalls and checks that existing registrations keep their original port and credentials before redaction. The [device tests](devices.rs) check flag and environment precedence, piped credentials, concurrent edits, invalid configurations and preservation of manual settings and comments. Offline tests never start or stop host services.

The default `"platform": "any"` runs on Linux and macOS. Use `"platform": "linux"` for staged installation and management with `DESTDIR`, and `"platform": "usb"` for interactive discovery, hot unplugging and automatic service startup. Use `"platform": "non_linux"` for behavior specific to other systems. The [Linux](testdata/cli-linux.input.json) and [non-Linux](testdata/cli-non-linux.input.json) help transcripts differ because only Linux supports `run`. [Device help and argument errors](testdata/cli-options.input.json) are shared.

USB tests use `unshare` to create private Linux user and mount namespaces. They provide simulated sysfs and `/dev/serial/by-id/` entries backed by real pseudo-terminals. A [systemctl stand-in](systemctl.sh) records each start and stop in a private `/run`. After each CLI command, the runner applies those requests in order. It runs `smsbridge run NAME` with the saved configuration under the storage audit. No host services or real devices are used. These tests report a skip if `unshare` is unavailable, unprivileged namespace creation is blocked or the `/usr/bin/systemctl` mount point is missing.

## Add a scenario

Create `tests/testdata/<name>.input.json`. Use synthetic phone numbers, messages and credentials. Snapshots and diffs include full SMS data.

For a delivery test, provide the modem’s initial contents and the HTTP responses. This is the complete [GSM padding case](testdata/gsm-padding.input.json).

```json
{
  "modem": {
    "inbox": [
      {
        "slot": 1,
        "pdu": "07915155100000F1040B915155102030F40000622152214365000731D98C56B3DD00"
      }
    ]
  },
  "webhook": { "responses": [200] }
}
```

The runner connects a modem named `modem` and starts the real bridge. The [modem](device.rs) answers the bridge’s listing and read commands from its inbox. The [webhook](webhook.rs) captures the actual POST and returns 200. The bridge must then read the slot again and delete it. All five steps appear in the [transcript](testdata/gsm-padding.output.snap).

- Use complete hex PDUs including the SMSC length byte. Each slot in an inbox must be unique.
- Use `"modem": {"inbox": []}` for an empty initial scan. Use `"modem": {}` to script the scan yourself, for example to inject a malformed reply. Omit `modem` for a CLI-only scenario or to connect named devices explicitly.
- Set `modem.receiver` to identify the default modem. For multiple foreground bridges, set `"receivers": {"office": "+12025550101", "home": "+12025550102"}`.
- The runner executes `events` after setup, then answers one POST per entry in `webhook.responses` on the selected modem. An empty array expects no further requests. Use a `webhook` event for a response needed midway through a script.
- For one SMS, a successful response covers its slots, including multipart segments. When an inbox contains distinct deliveries, identify the slots for each POST with `{"status": 200, "slots": [2, 3]}`. The [mixed-results case](testdata/mixed-webhook-results.input.json) keeps a failed SMS while deleting the successful one. The [multipart collision case](testdata/multipart-reference-collision.input.json) groups two slots into one delivery.

Run one scenario by its exact name.

```sh
cargo test --locked --test e2e -- gsm-padding --exact
```

The runner discovers new inputs automatically. [Insta](https://insta.rs/) compares each completed transcript with `<name>.output.snap` in the same directory. Unexpected traffic, missing replies, unfinished prompts, unanswered requests, privacy violations and storage audit failures stop the run before Insta can update the snapshot.

## Scripted events

Use events to control timing or override the usual replies. The [retry scenario](testdata/webhook-retry.input.json) holds a POST open while a notification arrives. The [unplug scenario](testdata/usb-unplug.input.json) disconnects a modem while the CLI waits for input.

### Commands and devices

| Event                                  | Action                                                                                                                                      |
| -------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `{"cli": ["device", "list"]}`          | Run the command with the storage audit on Linux. Use this for help, listings and noninteractive failures.                                   |
| `{"admin": ["--install"]}`             | Run a successful installation, device addition or removal in the disposable Linux image. These operations may write to the image.           |
| `{"tty": ["device", "add", "office"]}` | Start an interactive registration on a real terminal. Connected modems answer probes as the CLI sends them.                                 |
| `{"input": "1"}`                       | Answer the current prompt. Use `"$WEBHOOK_URL"` for the test server. Hidden input is redacted.                                              |
| `{"connect": "alpha"}`                 | Attach and select a modem. Pass its actual port to the CLI with `"$PORT"`.                                                                  |
| `{"disconnect": "alpha"}`              | Unplug a modem. Both plugging and unplugging are allowed during a prompt.                                                                   |
| `{"device": "alpha"}`                  | Select an existing modem for subsequent serial and webhook events.                                                                          |
| `"start"`                              | Start a foreground bridge on the selected modem and handle initialization.                                                                  |
| `{"run": "office"}`                    | Run a registered service using its saved TOML on standard input. The registered port selects the hardware, which can have a different name. |
| `"stop"` or `"restart"`                | Stop cleanly or restart with fresh process state. Supply the next scan after a restart.                                                     |

Noninteractive `device add` commands receive the test server URL on standard input. Successful noninteractive registration requires a receiver and a port. Use `tty` for a live prompt, even when discovery is expected to fail before the first prompt.

### Modem and HTTP interactions

| Event                                                  | Action                                                                                                                                      |
| ------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `{"scan": []}`                                         | Replace the simulated inbox, answer a listing and serve the requested slots in wire order.                                                  |
| `{"notify": {"slot": 1, "pdu": "…"}}`                  | Store or replace a message, send a notification and answer the read.                                                                        |
| `{"read": {"slot": 1, "pdu": "…"}}`                    | Supply a slot’s contents during a read without sending a notification.                                                                      |
| `{"at": {"command": "AT+CMGL=4", "reply": ["ERROR"]}}` | Require an exact command and give a raw reply.                                                                                              |
| `{"expect": "AT+CMGL=4"}` and `{"send": ["OK"]}`       | Split a command and its reply across steps. Use `send` alone for unsolicited modem lines.                                                   |
| `{"webhook": 200}`                                     | Capture the next POST for the selected receiver and reply immediately.                                                                      |
| `"hold_webhook"` and `{"respond": 204}`                | Capture a POST and reply later. Each bridge can hold one request.                                                                           |
| `"drain"`                                              | Wait for outstanding verification and deletion pairs before switching devices or stopping a service. This happens automatically at the end. |
| `"quiet"`                                              | Wait 350 ms for unexpected serial activity and check for extra HTTP requests.                                                               |

The runner requires a successful SMS response and a fresh verification read from the simulated inbox before allowing deletion. To script a deletion failure, use a [read followed by a raw delete reply](testdata/failed-deletion-retry.input.json). A heartbeat cannot authorize a deletion. Replacing a slot while a request is pending invalidates the old confirmation. For multipart messages, the transcript sorts only complete read/delete pairs by slot after checking wire order.

Optional top-level settings include `"heartbeat": true` for foreground health reports and `"multipart_timeout_secs": 2` to shorten assembly time. Registered services use their own configuration. Set `"manual_storage": true` to script the storage queries after `AT+CNMI`. The default modem reports one SIM store (`SM`).

## Format test data

Run `make fmt` from the project root to format Rust with rustfmt and supported files across the repository, including JSON input scripts and Markdown, with [Prettier](https://prettier.io/). Use `make fmt-check` to check formatting without changing files. Both commands expect `prettier` on your `PATH`. Insta manages the `.output.snap` files separately.

## Reading a snapshot

Step numbers start at 01 and include automatic setup, scripted events and final exchanges. Brackets identify the modem. `>` marks a command from the bridge and `<` marks a reply or notification from the modem. A single step can include several exchanges.

```text
05. notify [modem]
    < +CMTI: "SM",7
    > AT+CMGR=7
    < +CMGR: 1,,29
    < $PDU(1, lowercase)
    < OK

06. respond [modem]  -> HTTP 503
```

In the [retry transcript](testdata/webhook-retry.output.snap), compare the POST in step 04 with the retry in step 09. Each request shows the path, the `Idempotency-Key` header when present and the full JSON body. The temporary server address is omitted. The HTTP status appears on the step that sends the response.

All command modes appear as `cli` steps with the arguments, output streams and exit code when the command finishes. Input steps keep prompts and answers separate. Quoted lines preserve empty strings and trailing spaces. Hidden inputs and credentials stay redacted.

In mock replies, `$PDU(1)` stands for the first distinct long hex message in the [input script](testdata/webhook-retry.input.json). The same bytes reuse the same number across reads, notifications and deletions. `$PDU(1, lowercase)` indicates the same message sent in lowercase hex. Short fragments and non-hex lines stay visible. These substitutions never apply to webhook data or CLI output.

## Review and update snapshots

A new or changed output fails the test and normally produces a pending `.output.snap.new` file locally. Git ignores these pending files. Install the [Insta CLI](https://insta.rs/docs/cli/) once with `cargo install cargo-insta --locked` to review and accept changes.

```sh
cargo insta review
```

To accept one pending snapshot, run `cargo insta accept --snapshot gsm-padding.output.snap`. To rerun the suite and automatically accept all pending changes, use the following command.

```sh
cargo insta test --accept
```

Commit the input and accepted snapshot together. The CLI is optional for normal test runs. Use `INSTA_UPDATE=no cargo test --locked` to check snapshots without creating pending files.
