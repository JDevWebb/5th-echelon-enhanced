//! The launcher's connection test (0.5.8): once per launch (and on Check again, and again soon
//! while it fails) a real HTTPS request, with the certificate checked, to the network's directory
//! and to the player's server. A DNS filter that answers with its own machine's address passes
//! "the name resolves" and "the port is open", and then fails every request, which is what a
//! player saw as "doesn't answer as a network of servers" next to a saved list of old servers.
//! A failure is told in plain English ([`setup::net_diag`]).

use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use setup::diagnose::Link;
use setup::net_diag;
use setup::net_diag::Problem;

/// How long a test that passed holds.
const HOLDS: Duration = Duration::from_secs(10 * 60);
/// How long one that failed holds: soon again, since a player who just changed their DNS is
/// waiting, but not every refresh (the checklist asks every 30 s).
const HOLDS_FAILED: Duration = Duration::from_secs(60);
/// How long a request is waited for.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The problem a failed request to `url`'s host was.
pub fn problem_of(url: &str, e: &reqwest::Error) -> Problem {
    let host = setup::net_log::host_of(url);
    let mut cause = setup::net_log::chain(e);
    if e.is_timeout() && !cause.to_ascii_lowercase().contains("time") {
        cause.push_str(": timed out");
    }
    net_diag::explain(host, &cause, &net_diag::resolve(host))
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| setup::net_log::chain(&e))
}

/// Whether `url` (`https://host[:port]`) answers over HTTPS with a certificate that is its own:
/// any HTTP answer counts (a game server's API port isn't a web page); a redirect doesn't (a
/// filter's block page).
pub async fn probe_https(url: &str) -> Result<(), Problem> {
    let host = setup::net_log::host_of(url);
    let client = client().map_err(|e| net_diag::explain(host, &e, &net_diag::resolve(host)))?;
    match client.get(url).send().await {
        Ok(resp) if resp.status().is_redirection() => {
            let to = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or("somewhere else");
            Err(net_diag::not_ours(host, &format!("a redirect to {}", to.chars().take(80).collect::<String>())))
        }
        Ok(_) => Ok(()),
        Err(e) => Err(problem_of(url, &e)),
    }
}

static LAST: Mutex<Option<(String, Instant, bool, Vec<Link>)>> = Mutex::new(None);

/// Forgets the last test, so the next one runs: Check again, and a changed network or server.
pub fn forget() {
    *LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// The test of `directory` (the network's coordinator) and, for a server with an HTTPS API that
/// the game reaches directly, `server_url`. Reuses the last one while it holds.
pub fn test(directory: Option<&str>, server_url: Option<&str>) -> Vec<Link> {
    let key = format!("{}\n{}", directory.unwrap_or(""), server_url.unwrap_or(""));
    {
        let last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((k, at, ok, links)) = last.as_ref() {
            if *k == key && at.elapsed() < if *ok { HOLDS } else { HOLDS_FAILED } {
                return links.clone();
            }
        }
    }
    let links: Vec<Link> = crate::services::rt().block_on(async {
        let dir = async {
            match directory {
                Some(url) => Some(Link {
                    what: "the network's directory",
                    host: setup::net_log::host_of(url).to_string(),
                    problem: crate::network::check_coordinator(&crate::network::network_url(url)).await.err(),
                }),
                None => None,
            }
        };
        let server = async {
            match server_url {
                Some(url) => Some(Link {
                    what: "your server",
                    host: setup::net_log::host_of(url).to_string(),
                    problem: probe_https(url).await.err(),
                }),
                None => None,
            }
        };
        let (d, s) = tokio::join!(dir, server);
        d.into_iter().chain(s).collect()
    });
    for l in &links {
        match &l.problem {
            Some(p) => setup::net_log::failed("Connection test", &l.host, &format!("{:?}: {}", p.kind, p.cause)),
            None => setup::net_log::answered("Connection test", &l.host),
        }
    }
    let ok = links.iter().all(|l| l.problem.is_none());
    *LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((key, Instant::now(), ok, links.clone()));
    links
}
