# End-to-end tests

Run `cargo test --locked` to exercise the compiled `smsbridge` binary. [The CLI tests](cli.rs) check configuration errors and the HTTP startup warning. The [scenario runner](e2e/main.rs) connects each process to its own pseudo-terminal and loopback HTTP server. It gives the bridge an empty, read-only working directory and checks that it stays empty. No real modem or webhook is needed.

## Add a scenario

Copy the [GSM input](scenarios/gsm-padding.input.json) and [expected output](scenarios/gsm-padding.output.json) into `tests/scenarios/` under a new name. Cargo discovers each pair automatically.

- `<name>.input.json` scripts the modem and the HTTP responses.
- `<name>.output.json` lists the deliveries the bridge should attempt, in order. Use `[]` for no deliveries.

Each webhook event has a `destination` of `"webhook"`, the request `path`, the JSON `payload` and an `idempotency_key` when present. The runner checks that the request is a JSON POST. It omits the temporary server address. A retry appears as another event, even if the first request failed. Other destinations can use the same array with their own fields.

Run a single case with its exact name.

```sh
cargo test --locked --test e2e -- gsm-padding --exact
```

Normal runs only read the fixtures. Missing files fail the test. JSON object key order and whitespace are ignored. Differences in values or array order produce a diff. To create a missing output or refresh a deliberately changed one, run the following and review the resulting file.

```sh
SMSBRIDGE_UPDATE_GOLDENS=1 cargo test --locked --test e2e -- gsm-padding --exact
```

## Script format

The input object contains a `steps` array. The runner handles modem initialization through `AT+CNMI` and reports a single SIM store (`SM`) by default. A message object contains a numeric `slot` and the complete hex `pdu`, including the SMSC length byte.

| Step | What the mock does |
| --- | --- |
| `{"scan": []}` | Answer the inbox scan. Supply message objects in the array to list SMS and answer each subsequent read. |
| `{"notify": {"slot": 1, "pdu": "…"}}` | Send a new-SMS notification for the SIM and answer the read. |
| `{"read": {"slot": 1, "pdu": "…"}}` | Answer a read without sending a notification. |
| `{"delete": [1, 2]}` | Require a verification read of each recorded message before its deletion. Accept either slot order. |
| `{"at": {"command": "AT+CMGL=4", "reply": ["ERROR"]}}` | Expect the exact AT command and send the given lines, including the final result. |
| `{"send": ["RDY"]}` | Send unsolicited lines. |
| `{"webhook": 200}` | Record the next HTTP request and respond with the specified status. |
| `"hold_webhook"` and `{"respond": 204}` | Record a request and delay the response until the second step. |
| `"quiet"` | Check for 350 ms that the bridge sends no commands or new requests. The runner also checks this at the end. |
| `"restart"` | Stop the bridge and start a new process with fresh storage. Script the next modem scan explicitly. |

Set `manual_storage` to `true` to script the storage queries yourself, `heartbeat` to `true` to enable health reports, or `multipart_timeout_secs` to shorten the real assembly timeout. These optional fields sit alongside `steps`.

See [webhook retry](scenarios/webhook-retry.input.json), [restart recovery](scenarios/restart-after-failure.input.json) and [interleaved modem messages](scenarios/interleaved-sms-indications.input.json) for longer scripts.
