# End-to-end tests

Run `cargo test --locked` to exercise the compiled `smsbridge` binary. The [scenario runner](e2e.rs) executes each JSON script in order. Every input event has one entry at the same position in the output snapshot.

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

USB tests use `unshare` to create private Linux user and mount namespaces. They provide simulated sysfs and `/dev/serial/by-id/` entries backed by real pseudo-terminals. A [systemctl stand-in](systemctl.sh) records unit state in a private `/run`. The runner starts the actual `smsbridge run NAME` process with the saved configuration under the storage audit. No host services or real devices are used. These tests report a skip if `unshare` is unavailable, unprivileged namespace creation is blocked or the `/usr/bin/systemctl` mount point is missing.

## Add a scenario

Create `tests/testdata/<name>.input.json`. Use synthetic phone numbers, messages and credentials. The fixtures, diffs and webhook payloads include full SMS data.

```json
{
  "events": [
    { "connect": "modem" },
    "start",
    { "expect": "AT+CMGL=4" },
    { "send": ["OK"] },
    "stop"
  ]
}
```

The runner finds new inputs automatically. [Insta](https://insta.rs/) compares the transcript with `<name>.output.snap` in the same directory. The snapshot has a short metadata header linking to the input, followed by a numbered text transcript. The runner only submits a completed script to Insta. Unexpected commands, missing replies, unfinished prompts, unanswered HTTP requests and storage audit failures always fail the test.

Run one scenario by its exact name.

```sh
cargo test --locked --test e2e -- gsm-padding --exact
```

## Events

A modem name identifies the hardware in the script. It can differ from the registered service name. Connecting selects a modem. A registered service selects the modem whose port matches the saved configuration.

| Event                                                  | Action and recorded result                                                                                                                          |
| ------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `{"cli": ["device", "list"]}`                          | Run the binary with the given arguments. Capture stdout, stderr, exit code and any changes to the private configuration.                            |
| `{"input": "1"}`                                       | Answer a prompt and record output up to the next prompt or exit. Use `"$WEBHOOK_URL"` for the test server. Hidden inputs are redacted.              |
| `{"connect": "alpha"}`                                 | Create a modem and report its stable test path. Use `"$PORT"` as a CLI argument to pass the selected modem's actual port.                           |
| `{"disconnect": "alpha"}`                              | Unplug the modem. This also works while the CLI waits for input.                                                                                    |
| `{"device": "alpha"}`                                  | Select an existing modem for subsequent serial and webhook events.                                                                                  |
| `"start"`                                              | Start a foreground bridge using environment settings. Record the initialization exchanges.                                                          |
| `{"cli": ["run", "office"]}`                           | Start a registered service using the actual staged TOML file on standard input.                                                                     |
| `"stop"` or `"restart"`                                | Stop the selected process cleanly or restart with fresh in-memory state. Script the next scan explicitly after a restart.                           |
| `{"expect": "AT+CMGL=4"}`                              | Require this exact command from the bridge. Send the response in a later event.                                                                     |
| `{"send": ["OK"]}`                                     | Write response lines or unsolicited notifications to the bridge.                                                                                    |
| `{"at": {"command": "AT+CMGL=4", "reply": ["ERROR"]}}` | Expect a command and reply in one event.                                                                                                            |
| `{"scan": []}`                                         | Answer an inbox scan. Include message objects to list messages and answer the subsequent reads.                                                     |
| `{"notify": {"slot": 1, "pdu": "…"}}`                  | Indicate an incoming SMS and answer the read.                                                                                                       |
| `{"read": {"slot": 1, "pdu": "…"}}`                    | Answer a read without sending a notification.                                                                                                       |
| `{"delete": [1, 2]}`                                   | Require each verification read followed by its deletion. Only the order of complete pairs within this event is normalized by slot.                  |
| `{"webhook": 200}`                                     | Capture the next JSON POST for the selected receiver and respond with this HTTP status.                                                             |
| `"hold_webhook"` and `{"respond": 204}`                | Capture a request, then answer it later on the same modem. One request can be held per modem.                                                       |
| `"quiet"`                                              | Wait 350 ms for unexpected commands on the selected modem and check for extra HTTP requests. The runner also checks for extra activity at shutdown. |

Use complete hex PDUs including the SMSC length byte. Each exchange records the actual command and mock response.

The following optional fields sit alongside `events`.

- `"receivers": {"alpha": "+12025550101", "beta": "+12025550102"}` assigns receivers to foreground bridges. They default to no receiver.
- `"heartbeat": true` enables foreground health reports and `"multipart_timeout_secs": 2` shortens the assembly timeout. Registered services use their own configuration.
- `"manual_storage": true` leaves the storage queries after `AT+CNMI` to the script. By default the mock reports a single SIM store (`SM`).

For `device add`, use consecutive `input` events for interactive prompts. A non-interactive add receives the test server URL on standard input and needs a receiver argument. An installation staged with `DESTDIR` also needs an explicit port.

## Format test data

Run `make fmt` from the project root to format Rust with rustfmt and supported files across the repository, including JSON input scripts and Markdown, with [Prettier](https://prettier.io/). Use `make fmt-check` to check formatting without changing files. Both commands expect `prettier` on your `PATH`. Insta manages the `.output.snap` files separately.

## Reading a snapshot

Step numbers match the input events, starting at 01. Brackets identify the modem. `>` marks a command from the bridge and `<` marks a reply or notification from the modem. A single step can include several exchanges.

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

CLI steps show the arguments, output streams and exit code when the command finishes. Input steps keep prompts and answers separate. Quoted lines preserve empty strings and trailing spaces. Hidden inputs and credentials stay redacted.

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
