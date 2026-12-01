//! Network failures written to the log so they can be told apart from afar (0.5.8): what failed,
//! the whole cause (a refused connection, a timeout, a certificate the launcher doesn't trust,
//! a name that doesn't resolve) rather than "didn't answer", and the addresses the name resolved
//! to here, which show a DNS that sends a name somewhere else (a player's provider answered
//! `scbl.jdevwebb.net` with its own addresses, and every connection "succeeded" to the wrong
//! machine). Said once while it keeps failing the same way, again when the cause changes or
//! every ten minutes with a count, and once when it answers again.

use std::collections::HashMap;
use std::net::ToSocketAddrs;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// How often a failure that doesn't change is said again.
const REPEAT: Duration = Duration::from_secs(10 * 60);

/// An error and every error under it, `outer: inner: innermost`, each said once (libraries often
/// repeat the inner one's text in their own).
pub fn chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut next = Some(e);
    while let Some(e) = next {
        let text = e.to_string();
        if !text.is_empty() && !parts.iter().any(|p| p.contains(&text)) {
            parts.push(text);
        }
        next = e.source();
    }
    parts.join(": ")
}

/// The host in `url` (`https://host:port/path`), or `url` itself when it isn't one.
pub fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    if let Some(v6) = authority.strip_prefix('[') {
        return v6.split(']').next().unwrap_or(v6);
    }
    authority.split(':').next().unwrap_or(authority)
}

/// What `host` resolves to on this PC, every address, or why it doesn't. Run after a failure,
/// when the system has just looked the name up, so it answers from its cache.
pub fn addresses(host: &str) -> String {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return host.to_string();
    }
    match (host, 0).to_socket_addrs() {
        Ok(addrs) => {
            let mut list: Vec<String> = Vec::new();
            for a in addrs {
                let ip = a.ip().to_string();
                if !list.contains(&ip) {
                    list.push(ip);
                }
            }
            if list.is_empty() {
                "no addresses".to_string()
            } else {
                list.join(", ")
            }
        }
        Err(e) => format!("doesn't resolve ({e})"),
    }
}

struct Seen {
    why: String,
    said: Instant,
    since: u32,
}

fn seen() -> std::sync::MutexGuard<'static, HashMap<String, Seen>> {
    static SEEN: std::sync::LazyLock<Mutex<HashMap<String, Seen>>> = std::sync::LazyLock::new(Mutex::default);
    SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What to say about a failure of `key`, given what was said before (None: nothing now).
fn note(all: &mut HashMap<String, Seen>, key: &str, why: &str, now: Instant) -> Option<String> {
    match all.get_mut(key) {
        Some(s) if s.why == why && now.duration_since(s.said) < REPEAT => {
            s.since += 1;
            None
        }
        Some(s) if s.why == why => {
            let times = s.since + 1;
            s.said = now;
            s.since = 0;
            Some(format!(" (still, {times} times in {} min)", REPEAT.as_secs() / 60))
        }
        _ => {
            all.insert(
                key.to_string(),
                Seen {
                    why: why.to_string(),
                    said: now,
                    since: 0,
                },
            );
            Some(String::new())
        }
    }
}

/// Logs that `what` on `host` failed and why, with the addresses `host` resolves to.
pub fn failed(what: &str, host: &str, why: &str) {
    let key = format!("{what}\n{}", host.to_ascii_lowercase());
    let Some(again) = note(&mut seen(), &key, why, Instant::now()) else { return };
    tracing::warn!("{what}: {host} failed: {why} [{host} -> {}]{again}", addresses(host));
}

/// Why `what` on `host` last failed, while it hasn't answered since.
pub fn last(what: &str, host: &str) -> Option<String> {
    seen().get(&format!("{what}\n{}", host.to_ascii_lowercase())).map(|s| s.why.clone())
}

/// Logs that `what` on `host` works again, if its failure was logged.
pub fn answered(what: &str, host: &str) {
    let key = format!("{what}\n{}", host.to_ascii_lowercase());
    if seen().remove(&key).is_some() {
        tracing::info!("{what}: {host} answers again");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct E(&'static str, Option<Box<E>>);
    impl std::fmt::Display for E {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for E {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|e| e as _)
        }
    }

    #[test]
    fn the_whole_cause_once_each() {
        let e = E(
            "error sending request",
            Some(Box::new(E(
                "client error (Connect)",
                Some(Box::new(E("Connect", Some(Box::new(E("connection refused", None)))))),
            ))),
        );
        assert_eq!(chain(&e), "error sending request: client error (Connect): connection refused");
        assert_eq!(chain(&E("", Some(Box::new(E("timed out", None))))), "timed out");
    }

    #[test]
    fn hosts_from_urls() {
        assert_eq!(host_of("https://scbl.jdevwebb.net/v1/servers"), "scbl.jdevwebb.net");
        assert_eq!(host_of("https://de1.example:8443"), "de1.example");
        assert_eq!(host_of("http://[2001:db8::1]:80/x"), "2001:db8::1");
        assert_eq!(host_of("scbl.jdevwebb.net"), "scbl.jdevwebb.net");
        assert_eq!(addresses("10.0.0.1"), "10.0.0.1");
    }

    #[test]
    fn said_once_then_on_change_or_every_ten_minutes() {
        let mut all = HashMap::new();
        let t = Instant::now();
        assert_eq!(note(&mut all, "k", "refused", t).as_deref(), Some(""));
        assert_eq!(note(&mut all, "k", "refused", t + Duration::from_secs(5)), None);
        assert_eq!(note(&mut all, "k", "refused", t + Duration::from_secs(60)), None);
        assert_eq!(note(&mut all, "k", "timed out", t + Duration::from_secs(61)).as_deref(), Some(""), "a new cause");
        assert_eq!(note(&mut all, "k", "timed out", t + Duration::from_secs(62)), None);
        assert_eq!(
            note(&mut all, "k", "timed out", t + Duration::from_secs(61 + 600)).as_deref(),
            Some(" (still, 2 times in 10 min)")
        );
        assert_eq!(note(&mut all, "other", "refused", t).as_deref(), Some(""), "by key");
    }
}
