use crate::provider::{Provider, identifier, path_segment};
use serde_json::Value;
use std::collections::HashMap;
use std::thread;
use std::time::Duration;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const POLL_INTERVAL: Duration = Duration::from_secs(10);
const MAX_AGE: time::Duration = time::Duration::seconds(30);
const MAX_FUTURE: time::Duration = time::Duration::seconds(5);

struct Calls {
    started: OffsetDateTime,
    seen: HashMap<String, OffsetDateTime>,
    cameras: HashMap<String, String>,
}

impl Calls {
    fn fresh(&mut self, rows: &[Value], now: OffsetDateTime) -> Vec<&str> {
        self.seen
            .retain(|_, delivered| now - *delivered <= MAX_AGE * 2);
        let mut events = Vec::new();
        for row in rows.iter().rev() {
            let (Some(camera), Some(id), Some(called)) = (
                identifier(&row["camera_number"]),
                row["uuid"].as_str().filter(|id| !id.is_empty()),
                row["called_at"]
                    .as_str()
                    .and_then(|date| OffsetDateTime::parse(date, &Rfc3339).ok()),
            ) else {
                continue;
            };
            let age = now - called;
            if called < self.started
                || age < -MAX_FUTURE
                || age > MAX_AGE
                || self.seen.contains_key(id)
            {
                continue;
            }
            if let Some(reference) = self.cameras.get(&camera) {
                self.seen.insert(id.to_owned(), now);
                events.push(reference.as_str());
            }
        }
        events
    }
}

fn bell_path(reference: &str) -> String {
    let label = format!("Домофон Уфанет {}", reference[8..].to_ascii_uppercase());
    format!("/doorbell?{}", path_segment(&label))
}

fn signal(agent: &ureq::Agent, port: u16, reference: &str) -> bool {
    let url = format!("http://127.0.0.1:{port}{}", bell_path(reference));
    let result = agent.get(&url).call().and_then(|mut response| {
        response
            .body_mut()
            .with_config()
            .limit(4096)
            .read_json::<Value>()
    });
    result.is_ok_and(|body| body["error"].as_bool() == Some(false))
}

pub fn watch(provider: &Provider, port: u16, cameras: HashMap<String, String>) {
    let mut calls = Calls {
        started: OffsetDateTime::now_utc(),
        seen: HashMap::new(),
        cameras,
    };
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(4)))
        .build()
        .new_agent();
    let mut history_unavailable = false;
    let mut initial_poll = true;
    loop {
        thread::sleep(POLL_INTERVAL);
        let rows = match provider.call_history() {
            Ok(rows) => rows,
            Err(error) => {
                if !history_unavailable {
                    eprintln!("Ufanet Rust call history unavailable: {error}");
                }
                history_unavailable = true;
                continue;
            }
        };
        if initial_poll {
            eprintln!("Ufanet Rust call history polling active");
            initial_poll = false;
        }
        history_unavailable = false;
        for reference in calls.fresh(&rows, OffsetDateTime::now_utc()) {
            if signal(&agent, port, reference) {
                eprintln!("Ufanet Rust delivered a Homebridge doorbell event");
            } else {
                eprintln!("Ufanet Rust doorbell event was not acknowledged");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn delivers_only_fresh_known_calls_once_in_order() {
        let date = |s| OffsetDateTime::parse(s, &Rfc3339).unwrap();
        let mut calls = Calls {
            started: date("2026-11-30T10:00:00Z"),
            seen: HashMap::new(),
            cameras: HashMap::from([
                ("1".into(), "aaaaaaaaaaaa".into()),
                ("2".into(), "bbbbbbbbbbbb".into()),
            ]),
        };
        let now = date("2026-11-30T10:00:30Z");
        let newest =
            json!({"camera_number": 2, "uuid": "two", "called_at":"2026-11-30T15:00:28.95+05:00"});
        let oldest =
            json!({"camera_number": "1", "uuid": "one", "called_at":"2026-11-30T10:00:05Z"});
        let rows = [
            json!({"camera_number": 1, "uuid": "future", "called_at":"2026-11-30T10:00:36Z"}),
            newest,
            json!({"camera_number": 777, "uuid": "unknown", "called_at":"2026-11-30T10:00:20Z"}),
            oldest,
            json!({"camera_number": 2, "uuid": "before-start", "called_at":"2026-11-30T09:59:58Z"}),
        ];
        assert_eq!(calls.fresh(&rows, now), ["aaaaaaaaaaaa", "bbbbbbbbbbbb"]);
        assert!(calls.fresh(&rows, now).is_empty());
    }

    #[test]
    fn sends_the_existing_camera_ffmpeg_path_and_requires_acknowledgment() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        thread::scope(|scope| {
            scope.spawn(|| {
                let request = server.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
                assert_eq!(request.url(), "/doorbell?%D0%94%D0%BE%D0%BC%D0%BE%D1%84%D0%BE%D0%BD%20%D0%A3%D1%84%D0%B0%D0%BD%D0%B5%D1%82%20ABCD");
                request.respond(tiny_http::Response::from_string("{\"error\":false}")).unwrap();
                let request = server.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
                request.respond(tiny_http::Response::from_string("{\"error\":true}")).unwrap();
            });
            let agent = ureq::Agent::config_builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(3)))
                .build()
                .new_agent();
            assert!(signal(&agent, port, "01234567abcd"));
            assert!(!signal(&agent, port, "01234567abcd"));
        });
    }
}
