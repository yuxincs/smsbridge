# End-to-end tests

Run `cargo test --locked` to exercise the compiled `smsbridge` binary. [The CLI tests](cli.rs) check configuration errors, the HTTP startup warning and command-line options. The [scenario runner](e2e.rs) connects each process to a separate pseudo-terminal. All modems in a scenario share a loopback HTTP server. It gives the bridge an empty, read-only working directory and checks that it stays empty. No real modem or webhook is needed.

## Linux storage checks

On Linux, the [storage-audit crate](storage-audit/) uses `ptrace` to check forwarding, restarts, device listings and CLI failures. It follows threads and child processes, keeps the audit in memory and checks write destinations through `/proc`. It never reads write buffers or creates trace files. Both Linux CI jobs run these checks. On macOS the tests run the bridge directly.

Linux tests require kernel 5.3 or newer, a mounted `/proc` and permission to trace child processes. A missing or blocked tracer fails the tests. No external tracing tool is required. Cargo includes the crate only as a development dependency. A normal `cargo build --release --locked` builds just the bridge and its runtime dependencies.

The check rejects writable file opens, file and metadata changes, and shared writable file mappings. Even failed attempts and temporary files removed before exit count. The simulated serial port, sockets, pipes, event counters and `/dev/null` remain usable. A [CLI test](cli.rs) redirects a startup error to a read-only file and verifies that the failed write is detected.

This checks the system calls exercised during the suite. It cannot measure unrelated OS writes or prevent storage access in production.

## Linux installer and device checks

The [installation tests](install.rs) run the compiled binary with `--install` and `DESTDIR` set to a temporary image containing a stub systemd executable. This stages the installation without root privileges or a call to the host's systemd. Successful installation, registration and removal intentionally write files and run outside the storage audit. The storage audit verifies that images with a missing or non-executable systemd, or a symlink to a host executable, are rejected before any write. The tests check that both systemd units read one private `/etc/smsbridge.toml` file. They also cover one-time import of legacy environment files, preservation of settings on upgrade and refusal of unsafe files. The [CLI tests](cli.rs) pass the same TOML file to two processes and check that each opens its own simulated port under the storage audit.

The [device tests](devices.rs) use the same image to exercise `device add`, `device list` and `device remove`. They check that `--port` takes precedence over `SMSBRIDGE_SERIAL_PORT` and that offline registration without a port fails before writing. They verify that simultaneous registrations preserve distinct devices, that edits retain comments and other settings and that removing one modem leaves the others intact. Malformed TOML and configuration errors must leave the original file unchanged and keep secrets out of diagnostics. Listings and rejected registrations run under the storage audit. Offline tests never start or stop host services.

## Add a scenario

Copy [gsm-padding.input.json](testdata/gsm-padding.input.json) to `tests/testdata/<name>.input.json` and edit its steps. Use synthetic messages because the fixtures and failure diffs contain full SMS data.

The runner discovers each script automatically. Once the script completes, [Insta](https://insta.rs/) compares the recorded deliveries with `<name>.output.snap` in the same directory. The [example snapshot](testdata/gsm-padding.output.snap) has a short metadata header linking to the input, followed by a JSON array in delivery order. An empty array means no deliveries. A failed modem script cannot generate a replacement snapshot.

Each webhook event records the `destination`, request `path`, JSON `payload` and `idempotency_key` when present. The runner checks that the request is a JSON POST and omits the temporary server address. Each retry appears as a separate event. Other destinations can use the same array with their own fields.

Run one scenario by its exact name.

```sh
cargo test --locked --test e2e -- gsm-padding --exact
```

## Format test data

Run `make fmt` from the project root to format Rust with rustfmt and supported files across the repository, including JSON input scripts and Markdown, with [Prettier](https://prettier.io/). Use `make fmt-check` to check formatting without changing files. Both commands expect `prettier` on your `PATH`. Insta manages the `.output.snap` files separately.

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

## Script format

The input object contains a `steps` array. By default one process runs with no configured receiver. Supply `"receivers": ["+12025550101", "+12025550102"]` alongside `steps` to start two processes. The [multiple devices scenario](testdata/multiple-devices.input.json) delivers the same PDU from the same slot on both modems while one webhook response is pending.

Modem steps start on device 1. Webhook steps operate on the shared HTTP server. When several requests are held, `respond` answers the most recent one first.

The runner handles modem initialization through `AT+CNMI` and reports a single SIM store (`SM`) by default. A message object contains a numeric `slot` and the complete hex `pdu`, including the SMSC length byte.

| Step                                                   | What the mock does                                                                                          |
| ------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------- |
| `{"device": 2}`                                        | Select the second modem for subsequent serial operations and restarts.                                      |
| `{"scan": []}`                                         | Answer the inbox scan. Supply message objects in the array to list SMS and answer each subsequent read.     |
| `{"notify": {"slot": 1, "pdu": "…"}}`                  | Send a new-SMS notification for the SIM and answer the read.                                                |
| `{"read": {"slot": 1, "pdu": "…"}}`                    | Answer a read without sending a notification.                                                               |
| `{"delete": [1, 2]}`                                   | Require a verification read of each recorded message before its deletion. Accept either slot order.         |
| `{"at": {"command": "AT+CMGL=4", "reply": ["ERROR"]}}` | Expect the exact AT command and send the given lines, including the final result.                           |
| `{"send": ["RDY"]}`                                    | Send unsolicited lines.                                                                                     |
| `{"webhook": 200}`                                     | Record the next HTTP request and respond with the specified status.                                         |
| `"hold_webhook"` and `{"respond": 204}`                | Record a request and delay the response until the second step.                                              |
| `"quiet"`                                              | Check for 350 ms that the bridge sends no commands or new requests. The runner also checks this at the end. |
| `"restart"`                                            | Restart the selected bridge with fresh storage. Script the next modem scan explicitly.                      |

Set `manual_storage` to `true` to script the storage queries yourself, `heartbeat` to `true` to enable health reports, or `multipart_timeout_secs` to shorten the real assembly timeout. These optional fields sit alongside `steps`.

See [webhook retry](testdata/webhook-retry.input.json), [restart recovery](testdata/restart-after-failure.input.json) and [interleaved modem messages](testdata/interleaved-sms-indications.input.json) for longer scripts.
