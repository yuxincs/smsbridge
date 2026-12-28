use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use log::{info, warn};
use reqwest::{Url, blocking::Client, header::CONTENT_TYPE, redirect::Policy};

use crate::{config::Config, queue::Queue};

fn post(client: &Client, url: &Url, body: String, key: Option<&str>) -> Result<()> {
    let mut request = client
        .post(url.clone())
        .header(CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        request = request.header("Idempotency-Key", key);
    }
    // Both the destination URL and the response body may contain secrets.
    let status = request
        .body(body)
        .send()
        .map_err(reqwest::Error::without_url)?
        .status();
    ensure!(status.is_success(), "HTTP {}", status.as_u16());
    Ok(())
}

fn retry_seconds(attempts: u32) -> u64 {
    (5_u64 << attempts.min(6)).min(300)
}

pub fn run(config: &Config, queue: &Queue, stop: &AtomicBool, ready: &AtomicBool) -> Result<()> {
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;
    let mut health = serde_json::json!({"health": "ok"});
    if let Some(receiver) = &config.receiver {
        health["receiver"] = receiver.as_str().into();
    }
    let mut heartbeat = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        if let Some(item) = queue.next(Instant::now())? {
            match post(&client, &config.webhook, item.body.clone(), Some(&item.key)) {
                Ok(()) => {
                    queue.delivered(item);
                    info!("SMS delivered");
                }
                Err(error) => {
                    let delay = retry_seconds(item.attempts);
                    queue.retry(item, Instant::now() + Duration::from_secs(delay));
                    warn!("SMS delivery failed ({error}), retrying in {delay}s");
                }
            }
            continue;
        }

        // Heartbeats are ephemeral. Never enqueue or replay old health reports.
        if !config.health_interval.is_zero()
            && ready.load(Ordering::Relaxed)
            && Instant::now() >= heartbeat
        {
            if let Err(error) = post(&client, &config.webhook, health.to_string(), None) {
                warn!("heartbeat failed ({error})");
            }
            heartbeat = Instant::now() + config.health_interval;
        }
        queue.wait(stop);
    }
    Ok(())
}
