//! Polls the Twitch Helix API for whether the channel is actually live.
//!
//! Helix requires an access token; Michadame is a public client (no secret), so
//! this only runs when the user is logged in. Otherwise the status is `Unknown`.

use super::auth::StoredToken;
use crossbeam_channel::Receiver;
use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const STREAMS_URL: &str = "https://api.twitch.tv/helix/streams";
const POLL_EVERY: Duration = Duration::from_secs(60);
const RETRY_AFTER_ERROR: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq)]
pub enum StreamStatus {
    /// Not known (not logged in, request failed, ...). Carries the reason.
    Unknown(String),
    Live {
        viewer_count: Option<u32>,
        broadcaster_id: Option<String>,
    },
    Offline,
}

/// Interpret a Helix `/streams` response body.
pub fn parse_streams_response(body: &serde_json::Value) -> Option<StreamStatus> {
    let data = body.get("data")?.as_array()?;
    let live_stream = data
        .iter()
        .find(|s| s.get("type").and_then(|t| t.as_str()) == Some("live"));
    Some(match live_stream {
        Some(s) => {
            let viewer_count = s
                .get("viewer_count")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let broadcaster_id = s
                .get("user_id")
                .and_then(|u| u.as_str())
                .map(str::to_string);
            StreamStatus::Live {
                viewer_count,
                broadcaster_id,
            }
        }
        None => StreamStatus::Offline,
    })
}

fn call_streams_api(
    channel: &str,
    token: &StoredToken,
) -> Result<ureq::Response, Box<ureq::Error>> {
    super::http_agent()
        .get(STREAMS_URL)
        .timeout(Duration::from_secs(15))
        .query("user_login", channel)
        .set("Client-Id", token.effective_client_id())
        .set("Authorization", &format!("Bearer {}", token.access_token))
        .call()
        .map_err(Box::new)
}

fn interpret_streams_result(result: Result<ureq::Response, Box<ureq::Error>>) -> StreamStatus {
    match result {
        Ok(resp) => {
            let body = resp
                .into_string()
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(serde_json::Value::Null);
            parse_streams_response(&body)
                .unwrap_or_else(|| StreamStatus::Unknown("unexpected response from Twitch".into()))
        }
        Err(err) => match *err {
            ureq::Error::Status(401, _) => StreamStatus::Unknown("Twitch login expired".into()),
            ureq::Error::Status(code, _) => {
                StreamStatus::Unknown(format!("Twitch API error {code}"))
            }
            other => StreamStatus::Unknown(other.to_string()),
        },
    }
}

fn query(channel: &str, token: &mut StoredToken) -> StreamStatus {
    match super::auth::ensure_valid(token) {
        Ok(Some(refreshed)) => *token = refreshed,
        Ok(None) | Err(super::auth::AuthError::Network(_)) => {}
        Err(super::auth::AuthError::Invalid(_)) => {
            return StreamStatus::Unknown("Twitch login expired".into());
        }
    }

    let result = match call_streams_api(channel, token) {
        Err(err) if matches!(*err, ureq::Error::Status(401, _)) => {
            match super::auth::force_refresh(token) {
                Ok(refreshed) => {
                    *token = refreshed;
                    call_streams_api(channel, token)
                }
                Err(_) => return StreamStatus::Unknown("Twitch login expired".into()),
            }
        }
        other => other,
    };

    interpret_streams_result(result)
}

/// Owns a polling thread; dropping it stops the thread.
pub struct LivePoller {
    pub channel: String,
    pub access_token: String,
    pub results: Receiver<StreamStatus>,
    stop: Arc<AtomicBool>,
}

impl Drop for LivePoller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl LivePoller {
    #[cfg(test)]
    pub fn mock(channel: String, access_token: String, results: Receiver<StreamStatus>) -> Self {
        Self {
            channel,
            access_token,
            results,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub fn spawn(channel: String, mut token: StoredToken, ctx: egui::Context) -> LivePoller {
    let (tx, rx) = crossbeam_channel::unbounded();
    let stop = Arc::new(AtomicBool::new(false));
    let poller = LivePoller {
        channel: channel.clone(),
        access_token: token.access_token.clone(),
        results: rx,
        stop: stop.clone(),
    };
    let _ = std::thread::Builder::new()
        .name("twitch-live".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let status = query(&channel, &mut token);
                let wait = match status {
                    StreamStatus::Unknown(_) => RETRY_AFTER_ERROR,
                    _ => POLL_EVERY,
                };
                if tx.send(status).is_err() {
                    break;
                }
                ctx.request_repaint_of(egui::ViewportId::ROOT);
                let until = Instant::now() + wait;
                while Instant::now() < until && !stop.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        });
    poller
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_offline_and_garbage() {
        let live = serde_json::json!({"data": [{"type": "live", "user_id": "123", "user_login": "x", "viewer_count": 42}], "pagination": {}});
        assert_eq!(
            parse_streams_response(&live),
            Some(StreamStatus::Live {
                viewer_count: Some(42),
                broadcaster_id: Some("123".into())
            })
        );
        let live_no_viewers =
            serde_json::json!({"data": [{"type": "live", "user_login": "x"}], "pagination": {}});
        assert_eq!(
            parse_streams_response(&live_no_viewers),
            Some(StreamStatus::Live {
                viewer_count: None,
                broadcaster_id: None
            })
        );
        let offline = serde_json::json!({"data": [], "pagination": {}});
        assert_eq!(
            parse_streams_response(&offline),
            Some(StreamStatus::Offline)
        );
        // Anything other than type "live" is not considered live.
        let other = serde_json::json!({"data": [{"type": ""}]});
        assert_eq!(parse_streams_response(&other), Some(StreamStatus::Offline));
        assert_eq!(
            parse_streams_response(&serde_json::json!({"error": "x"})),
            None
        );
    }
}
