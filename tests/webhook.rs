//! Capture actual HTTP requests, independent of the expected JSON.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tiny_http::{Method, Request, Response, Server};

use crate::TIMEOUT;

pub struct Webhook {
    server: Server,
    // A second modem can deliver while the first waits for a response.
    held: Vec<Request>,
    pub events: Vec<Value>,
}

impl Webhook {
    pub fn new() -> Result<Self> {
        let server = Server::http("127.0.0.1:0").map_err(anyhow::Error::from_boxed)?;
        Ok(Self {
            server,
            held: vec![],
            events: vec![],
        })
    }

    pub fn url(&self) -> String {
        format!("http://{}/sms", self.server.server_addr())
    }

    pub fn receive(&mut self) -> Result<()> {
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
        self.events.push(event);
        self.held.push(request);
        Ok(())
    }

    pub fn respond(&mut self, status: u16) -> Result<()> {
        ensure!(
            (200..600).contains(&status),
            "invalid HTTP response code {status}"
        );
        let request = self
            .held
            .pop()
            .context("no webhook waiting for a response")?;
        request.respond(Response::empty(status))?;
        Ok(())
    }

    pub fn check_complete(&self) -> Result<()> {
        ensure!(self.held.is_empty(), "missing response for held webhook");
        Ok(())
    }

    pub fn quiet(&self) -> Result<()> {
        if let Some(req) = self.server.try_recv()? {
            anyhow::bail!("unexpected {} to {}", req.method(), req.url());
        }
        Ok(())
    }
}
