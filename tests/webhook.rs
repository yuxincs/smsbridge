//! Capture actual HTTP requests, independent of the expected JSON.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use tiny_http::{Method, Request, Response, Server};

use crate::{
    TIMEOUT,
    transcript::{Step, line, word},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    pub responses: Vec<Reply>,
}

// A single SMS can span several slots. The rare mixed-inbox fixture can
// identify each batch explicitly without asking the mock to decode PDUs.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Reply {
    Status(u16),
    Batch { status: u16, slots: Vec<u32> },
}

pub struct Webhook {
    server: Server,
    pub url: String,
    sms_data: Vec<String>,
}

pub struct Pending {
    request: Request,
    pub sms: bool,
}

impl Webhook {
    pub fn new() -> Result<Self> {
        let server = Server::http("127.0.0.1:0").map_err(anyhow::Error::from_boxed)?;
        Ok(Self {
            url: format!("http://{}/sms", server.server_addr()),
            server,
            sms_data: Vec::new(),
        })
    }

    pub fn receive(&mut self, receiver: Option<&str>, out: &mut Step<'_>) -> Result<Pending> {
        let mut request = self
            .server
            .recv_timeout(TIMEOUT)?
            .context("timed out waiting for webhook")?;
        ensure!(request.method() == &Method::Post, "expected a POST");
        let header = |name: &'static str| {
            request
                .headers()
                .iter()
                .find(|h| h.field.equiv(name))
                .map(|h| h.value.as_str())
        };
        ensure!(
            header("Content-Type") == Some("application/json"),
            "expected JSON content type"
        );
        out.title
            .push_str(&format!("  POST {}", word(request.url())));
        if let Some(key) = header("Idempotency-Key") {
            out.lines.push(format!("Idempotency-Key: {}", line(key)));
        }
        let payload: Value = serde_json::from_reader(request.as_reader())?;
        ensure!(
            payload.get("receiver").and_then(Value::as_str) == receiver,
            "unexpected webhook receiver"
        );
        // Short fragments like "1" could also be timestamps or slot numbers.
        for field in ["sender", "content"] {
            if let Some(s) = payload[field].as_str().filter(|s| s.len() >= 5) {
                self.sms_data.push(s.to_owned());
            }
        }
        out.lines
            .extend(format!("{payload:#}").lines().map(str::to_owned));
        Ok(Pending {
            request,
            sms: payload["content"].is_string(),
        })
    }

    pub fn quiet(&self) -> Result<()> {
        ensure!(self.server.try_recv()?.is_none(), "unexpected webhook");
        Ok(())
    }

    pub fn check_output(&self, log: &str) -> Result<()> {
        ensure!(
            !self.sms_data.iter().any(|s| log.contains(s)),
            "SMS data leaked in bridge output"
        );
        Ok(())
    }
}

impl Pending {
    pub fn respond(self, status: u16, out: &mut Step<'_>) -> Result<()> {
        ensure!(
            (200..600).contains(&status),
            "invalid HTTP response code {status}"
        );
        self.request.respond(Response::empty(status))?;
        out.title.push_str(&format!("  -> HTTP {status}"));
        Ok(())
    }
}
