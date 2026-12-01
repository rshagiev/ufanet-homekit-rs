use crate::provider::{Provider, identifier, path_segment};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;
use std::{sync::Mutex, thread};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const POLL_INTERVAL: Duration = Duration::from_secs(10);
const MAX_AGE: time::Duration = time::Duration::seconds(30);
const MAX_FUTURE: time::Duration = time::Duration::seconds(5);
// SIP push and call history have no shared call ID.
const MATCH_WINDOW: time::Duration = time::Duration::seconds(2);

#[derive(Clone, Copy)]
enum Source<'a> {
    Push,
    History(&'a str),
}

struct Event {
    reference: String,
    called: OffsetDateTime,
    push: Option<OffsetDateTime>,
    history: Option<String>,
}

pub struct Doorbell {
    started: OffsetDateTime,
    events: Mutex<Vec<Event>>,
    cameras: HashMap<String, String>,
    agent: ureq::Agent,
    port: u16,
}

impl Doorbell {
    pub fn new(port: u16, cameras: HashMap<String, String>, started: OffsetDateTime) -> Self {
        Self {
            started,
            events: Mutex::new(Vec::new()),
            cameras,
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .max_redirects(0)
                .timeout_global(Some(Duration::from_secs(2)))
                .build()
                .new_agent(),
            port,
        }
    }

    fn deliver(
        &self,
        reference: &str,
        called: OffsetDateTime,
        now: OffsetDateTime,
        source: Source<'_>,
    ) -> bool {
        if called < self.started || now - called < -MAX_FUTURE || now - called > MAX_AGE {
            return false;
        }
        // Hold the lock through acknowledgement so concurrent sources cannot both ring.
        let mut events = self.events.lock().expect("doorbell events poisoned");
        events.retain(|event| now - event.called <= MAX_AGE * 2);
        if events.iter().any(|event| {
            event.reference == reference
                && match source {
                    Source::Push => event.push == Some(called),
                    Source::History(id) => event.history.as_deref() == Some(id),
                }
        }) {
            return true;
        }
        let counterpart = events
            .iter_mut()
            .filter(|event| {
                event.reference == reference
                    && (event.called - called).abs() <= MATCH_WINDOW
                    && match source {
                        Source::Push => event.push.is_none(),
                        Source::History(_) => event.history.is_none(),
                    }
            })
            .min_by_key(|event| (event.called - called).abs());
        if let Some(event) = counterpart {
            match source {
                Source::Push => event.push = Some(called),
                Source::History(id) => event.history = Some(id.to_owned()),
            }
            eprintln!(
                "Ufanet Rust matched doorbell push and history; timestamps differ by {} ms",
                (event.called - called).abs().whole_milliseconds()
            );
            return true;
        }
        if !signal(&self.agent, self.port, reference) {
            eprintln!("Ufanet Rust doorbell event was not acknowledged");
            return false;
        }
        let label = match source {
            Source::Push => "push",
            Source::History(_) => "history",
        };
        eprintln!(
            "Ufanet Rust delivered a HomeKit doorbell event via {label}; provider event age {} ms",
            (OffsetDateTime::now_utc() - called).whole_milliseconds()
        );
        events.push(Event {
            reference: reference.to_owned(),
            called,
            push: matches!(source, Source::Push).then_some(called),
            history: match source {
                Source::Push => None,
                Source::History(id) => Some(id.to_owned()),
            },
        });
        true
    }

    pub fn push(&self, reference: &str, timestamp_ms: i64) -> bool {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(timestamp_ms) * 1_000_000).is_ok_and(
            |called| self.deliver(reference, called, OffsetDateTime::now_utc(), Source::Push),
        )
    }

    fn history(&self, rows: &[Value], now: OffsetDateTime) {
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
            if let Some(reference) = self.cameras.get(&camera) {
                self.deliver(reference, called, now, Source::History(id));
            }
        }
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

pub fn watch(provider: &Provider, doorbell: &Doorbell) {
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
        doorbell.history(&rows, OffsetDateTime::now_utc());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merges_push_and_history_in_both_orders_without_losing_other_calls() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let now = OffsetDateTime::parse("2026-11-30T10:00:30Z", &Rfc3339).unwrap();
        let doorbell = Doorbell::new(
            port,
            HashMap::from([
                ("1".into(), "aaaaaaaaaaaa".into()),
                ("2".into(), "bbbbbbbbbbbb".into()),
            ]),
            now - time::Duration::seconds(20),
        );
        let history = |number, uuid, called_at| json!({"camera_number": number, "uuid": uuid, "called_at": called_at});
        let push = |age| {
            doorbell.deliver(
                "aaaaaaaaaaaa",
                now - time::Duration::seconds(age),
                now,
                Source::Push,
            )
        };
        thread::scope(|scope| {
            scope.spawn(|| {
                for suffix in ["AAAA", "AAAA", "AAAA", "BBBB", "BBBB"] {
                    let request = server
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap()
                        .unwrap();
                    assert!(request.url().ends_with(suffix));
                    request
                        .respond(tiny_http::Response::from_string("{\"error\":false}"))
                        .unwrap();
                }
                assert!(
                    server
                        .recv_timeout(Duration::from_millis(100))
                        .unwrap()
                        .is_none()
                );
            });
            let first = history(1, "first", "2026-11-30T15:00:18+05:00");
            let second = history(1, "second", "2026-11-30T10:00:21Z");
            let third = history(1, "third", "2026-11-30T10:00:22Z");
            assert!(push(13));
            doorbell.history(std::slice::from_ref(&first), now);
            assert!(push(13));
            doorbell.history(&[third, second, first], now);
            assert!(push(9));
            doorbell.history(
                &[
                    history(2, "future", "2026-11-30T10:00:36Z"),
                    history(77, "unknown", "2026-11-30T10:00:27Z"),
                    history(2, "before-start", "2026-11-30T10:00:05Z"),
                    history(2, "fifth", "2026-11-30T10:00:24Z"),
                    history(2, "fourth", "2026-11-30T10:00:23Z"),
                ],
                now,
            );
        });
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
