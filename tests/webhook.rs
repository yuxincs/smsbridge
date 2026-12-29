//! Capture actual HTTP requests, independent of the expected JSON.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tiny_http::{Method, Request, Response, Server};

use crate::TIMEOUT;

pub struct Webhook {
    server: Server,
    // A second modem can deliver while the first waits for a response.
    held: BTreeMap<String, Request>,
    sensitive: BTreeSet<String>,
}

impl Webhook {
    pub fn new() -> Result<Self> {
        let server = Server::http("127.0.0.1:0").map_err(anyhow::Error::from_boxed)?;
        Ok(Self {
            server,
            held: BTreeMap::new(),
            sensitive: BTreeSet::new(),
        })
    }

    pub fn url(&self) -> String {
        format!("http://{}/sms", self.server.server_addr())
    }

    pub fn receive(&mut self, device: &str, receiver: Option<&str>) -> Result<Value> {
        ensure!(
            !self.held.contains_key(device),
            "this modem already has a held request"
        );
        let mut request = self
            .server
            .recv_timeout(TIMEOUT)?
            .context("timed out waiting for webhook")?;
        ensure!(request.method() == &Method::Post, "expected a POST");
        ensure!(
            request
                .headers()
                .iter()
                .any(|h| h.field.equiv("Content-Type") && h.value.as_str() == "application/json"),
            "expected JSON content type"
        );
        let payload: Value = serde_json::from_reader(request.as_reader())?;
        ensure!(
            payload.get("receiver").and_then(Value::as_str) == receiver,
            "unexpected webhook receiver"
        );
        // Check logs independently of the approved webhook payload. Avoid
        // matching short fragments like "1" in a log timestamp or slot number.
        for field in ["sender", "content"] {
            if let Some(s) = payload[field].as_str().filter(|s| s.len() >= 5) {
                self.sensitive.insert(s.to_owned());
            }
        }
        let mut event = json!({
            "destination": "webhook",
            "path": request.url(),
            "payload": payload,
        });
        if let Some(key) = request
            .headers()
            .iter()
            .find(|h| h.field.equiv("Idempotency-Key"))
        {
            event["idempotency_key"] = Value::from(key.value.as_str());
        }
        self.held.insert(device.to_owned(), request);
        Ok(event)
    }

    pub fn respond(&mut self, device: &str, status: u16) -> Result<()> {
        ensure!(
            (200..600).contains(&status),
            "invalid HTTP response code {status}"
        );
        let request = self
            .held
            .remove(device)
            .context("no webhook waiting for a response")?;
        request.respond(Response::empty(status))?;
        Ok(())
    }

    pub fn check_output(&self, log: &str) -> Result<()> {
        ensure!(
            !self.sensitive.iter().any(|s| log.contains(s)),
            "SMS data leaked in bridge output"
        );
        Ok(())
    }

    pub fn check_device(&self, device: &str) -> Result<()> {
        ensure!(
            !self.held.contains_key(device),
            "missing response for held webhook"
        );
        Ok(())
    }

    pub fn check_complete(&self) -> Result<()> {
        ensure!(self.held.is_empty(), "missing response for held webhook");
        Ok(())
    }

    pub fn quiet(&self) -> Result<()> {
        ensure!(self.server.try_recv()?.is_none(), "unexpected webhook");
        Ok(())
    }
}
