//! Why a connection to a server failed, in plain English (0.5.8). A player whose DNS filter,
//! provider or antivirus answers in a server's place saw "doesn't answer as a network of servers"
//! and, behind it, a saved list of old servers. This tells those cases apart from the cause the
//! network stack gives (`net_log::chain`) and what the name resolves to here, and says what to do.
//! Pure: the launcher gathers the cause and the addresses, and shows the sentence.

use std::net::IpAddr;

/// What a name resolved to on this PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// Every address it gave.
    To(Vec<IpAddr>),
    /// The system's reason it gave none.
    Failed(String),
}

/// What `host` resolves to here (the system's resolver, as the game and launcher use it).
pub fn resolve(host: &str) -> Resolved {
    use std::net::ToSocketAddrs;
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Resolved::To(vec![ip]);
    }
    match (host, 0).to_socket_addrs() {
        Ok(addrs) => {
            let mut list: Vec<IpAddr> = Vec::new();
            for a in addrs {
                if !list.contains(&a.ip()) {
                    list.push(a.ip());
                }
            }
            if list.is_empty() {
                Resolved::Failed("no addresses".into())
            } else {
                Resolved::To(list)
            }
        }
        Err(e) => Resolved::Failed(e.to_string()),
    }
}

/// The kinds of failure that are told apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The name doesn't resolve: a DNS that doesn't know it or blocks it.
    NoName,
    /// The name resolves to an address that isn't on the internet (`0.0.0.0`, this PC, a
    /// private range): how a DNS filter blocks a name.
    Sinkhole,
    /// Something answered with a certificate that isn't the server's: a filter's or provider's
    /// "blocked" page, or an antivirus scanning secure connections.
    WrongCertificate,
    /// A certificate that has expired or isn't valid yet: the PC's date or time is wrong.
    Clock,
    /// The connection was cut during the handshake: usually a provider blocking by name.
    Cut,
    /// Nothing listening, or the connection was refused.
    Refused,
    /// No answer in time.
    TimedOut,
    /// It answered, but not as one of ours (a redirect, a page, something that isn't JSON).
    NotOurs,
    /// Anything else.
    Other,
}

/// A failure, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub kind: Kind,
    pub host: String,
    /// One line: what's wrong ("Your DNS is blocking scbl-coord.jdevwebb.net").
    pub title: String,
    /// What happened and likely why.
    pub why: String,
    /// What to do about it.
    pub fix: String,
    /// The technical cause, for the log and for support.
    pub cause: String,
}

impl Problem {
    /// Everything in one sentence run: for places with one line (the Servers page, a note).
    pub fn say(&self) -> String {
        format!("{} {} {}", self.title_dot(), self.why, self.fix)
    }

    fn title_dot(&self) -> String {
        if self.title.ends_with('.') {
            self.title.clone()
        } else {
            format!("{}.", self.title)
        }
    }

    /// The part a checklist row's detail shows (its title is the row's).
    pub fn detail(&self) -> String {
        format!("{} {}", self.why, self.fix)
    }
}

const DNS_FIX: &str = "Set your PC's DNS to Cloudflare's (1.1.1.1 and 1.0.0.1; not 1.1.1.2 or 1.1.1.3, which filter) or your router's, \
turn off any DNS filter such as NextDNS for this, then restart the launcher.";

/// Whether `ip` is no address on the internet: where a filter sends a name it blocks.
pub fn is_sinkhole(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_unspecified() || v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_broadcast() || v4.octets()[0] == 0,
        IpAddr::V6(v6) => v6.is_unspecified() || v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// The kind of failure `cause` (the whole error chain, in the network stack's words) is, given
/// what `host` resolved to.
pub fn kind(cause: &str, resolved: &Resolved) -> Kind {
    let c = cause.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| c.contains(w));
    match resolved {
        Resolved::Failed(_) => return Kind::NoName,
        Resolved::To(addrs) if !addrs.is_empty() && addrs.iter().all(|a| is_sinkhole(*a)) => return Kind::Sinkhole,
        Resolved::To(_) => {}
    }
    if has(&[
        "notvalidyet",
        "not valid yet",
        "expired",
        "certificate has expired",
        "notbefore",
        "notafter",
        "invalid date",
    ]) && has(&["cert"])
    {
        Kind::Clock
    } else if has(&[
        "unknownissuer",
        "unknown issuer",
        "notvalidforname",
        "not valid for name",
        "invalid peer certificate",
        "certificate verify failed",
        "self signed",
        "self-signed",
        "badsignature",
        "unable to get local issuer",
        "certificate",
        "unsupported certificate",
    ]) {
        Kind::WrongCertificate
    } else if has(&[
        "dns error",
        "failed to lookup",
        "no such host",
        "name or service not known",
        "nodename nor servname",
        "11001",
    ]) {
        Kind::NoName
    } else if has(&["refused", "10061"]) {
        Kind::Refused
    } else if has(&["timed out", "timeout", "deadline has elapsed", "10060"]) {
        Kind::TimedOut
    } else if has(&[
        "reset",
        "10054",
        "close_notify",
        "unexpected eof",
        "unexpected end of file",
        "connection closed",
        "broken pipe",
        "handshake",
        "tls",
        "10053",
    ]) {
        Kind::Cut
    } else {
        Kind::Other
    }
}

fn list(addrs: &[IpAddr]) -> String {
    addrs.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

/// The problem a failed request to `host` was. `cause` is the error chain; `resolved` what the
/// name gave here.
pub fn explain(host: &str, cause: &str, resolved: &Resolved) -> Problem {
    let kind = kind(cause, resolved);
    let (title, why, fix) = match (kind, resolved) {
        (Kind::NoName, _) => (
            format!("Your DNS can't find {host}"),
            "The name isn't known to the DNS your PC uses: your provider's, or a filter on your PC or router has blocked it (some wrongly flag game servers as malware).".to_string(),
            DNS_FIX.to_string(),
        ),
        (Kind::Sinkhole, Resolved::To(addrs)) => (
            format!("Your DNS is blocking {host}"),
            format!(
                "Your DNS sent {host} to {}, which isn't on the internet: that's how a DNS filter or your provider blocks a name (some wrongly flag game servers as malware).",
                list(addrs)
            ),
            DNS_FIX.to_string(),
        ),
        (Kind::WrongCertificate, _) => (
            format!("Something is answering in {host}'s place"),
            format!(
                "The connection reached a machine that isn't ours: its certificate isn't {host}'s. A DNS filter or your provider is sending you to its own page, or your antivirus is scanning secure connections. It's not {host}'s fault, and it isn't safe to click through."
            ),
            format!("{DNS_FIX} If it stays, turn off HTTPS or web scanning in your antivirus (or allow jdevwebb.net)."),
        ),
        (Kind::Clock, _) => (
            "Your PC's date or time is wrong".to_string(),
            format!("{host}'s certificate looks out of date from where your PC's clock stands, so secure connections are refused."),
            "Set the date and time automatically (Windows Settings › Time & language), then restart the launcher.".to_string(),
        ),
        (Kind::Cut, _) => (
            format!("The connection to {host} is being cut"),
            "It started, then was closed before anything came back. That's what happens when your provider, a firewall or a filter blocks a server by its name, so a DNS change may not help.".to_string(),
            "Try another connection (a phone's hotspot) or a VPN to see if it's your provider, and tell the support team on Discord.".to_string(),
        ),
        (Kind::Refused, _) => (
            format!("{host} refused the connection"),
            "Nothing is accepting connections there from your PC: the server may be down for a moment, or a firewall or filter is refusing it.".to_string(),
            "Try again in a few minutes. If other sites work and it stays, set your DNS to 1.1.1.1 and 1.0.0.1, and check your firewall and antivirus.".to_string(),
        ),
        (Kind::TimedOut, _) => (
            format!("{host} didn't answer in time"),
            "Your PC reached for it but nothing came back: the server may be down for a moment, or a firewall or your provider is dropping the traffic.".to_string(),
            "Try again in a few minutes. If other sites work and it stays, set your DNS to 1.1.1.1 and 1.0.0.1, and check your firewall and antivirus.".to_string(),
        ),
        (Kind::Sinkhole | Kind::NotOurs | Kind::Other, _) => (
            format!("Couldn't reach {host}"),
            format!("Something on the way stopped it ({cause})."),
            "Check your internet connection, firewall and antivirus, or set your DNS to 1.1.1.1 and 1.0.0.1; if it stays, tell the support team on Discord.".to_string(),
        ),
    };
    Problem {
        kind,
        host: host.to_string(),
        title,
        why,
        fix,
        cause: cause.to_string(),
    }
}

/// A server answered, but not as the network's: `what` it sent ("a redirect to http://x", "a
/// page that isn't JSON").
pub fn not_ours(host: &str, what: &str) -> Problem {
    Problem {
        kind: Kind::NotOurs,
        host: host.to_string(),
        title: format!("{host} answered with a page that isn't ours"),
        why: format!(
            "What came back ({what}) wasn't from the network's server: a filter, your provider or a sign-in page (a hotel's or school's Wi-Fi) is answering in its place."
        ),
        fix: DNS_FIX.to_string(),
        cause: what.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(ips: &[&str]) -> Resolved {
        Resolved::To(ips.iter().map(|i| i.parse().unwrap()).collect())
    }

    #[test]
    fn a_name_that_doesnt_resolve_is_a_dns_problem() {
        let r = Resolved::Failed("No such host is known. (os error 11001)".into());
        let p = explain("scbl-coord.jdevwebb.net", "dns error: failed to lookup address information", &r);
        assert_eq!(p.kind, Kind::NoName);
        assert!(p.say().contains("1.1.1.1") && p.say().contains("not 1.1.1.2"));
    }

    #[test]
    fn a_filters_sinkhole_address_is_named() {
        for ip in ["0.0.0.0", "127.0.0.1", "192.168.1.1", "10.1.2.3", "169.254.1.1", "::", "fe80::1"] {
            let p = explain("scbl.jdevwebb.net", "error sending request", &to(&[ip]));
            assert_eq!(p.kind, Kind::Sinkhole, "{ip}");
            assert!(p.why.contains(ip));
        }
        assert_eq!(kind("error sending request", &to(&["167.114.96.16"])), Kind::Other);
        assert_eq!(
            kind("error sending request", &to(&["0.0.0.0", "167.114.96.16"])),
            Kind::Other,
            "one real address isn't a sinkhole"
        );
    }

    #[test]
    fn a_certificate_that_isnt_ours_is_something_answering_in_its_place() {
        for cause in [
            "error sending request: client error (Connect): invalid peer certificate: UnknownIssuer",
            "error sending request: invalid peer certificate: NotValidForName",
            "error sending request: invalid peer certificate: NotValidForNameContext { expected: DnsName(\"x\"), presented: [] }",
            "tls: certificate verify failed",
        ] {
            assert_eq!(kind(cause, &to(&["203.0.113.5"])), Kind::WrongCertificate, "{cause}");
        }
        let p = explain("scbl-coord.jdevwebb.net", "invalid peer certificate: UnknownIssuer", &to(&["203.0.113.5"]));
        assert!(p.why.contains("antivirus") && p.why.contains("click through"));
    }

    #[test]
    fn a_wrong_clock_is_told_from_a_wrong_certificate() {
        assert_eq!(kind("invalid peer certificate: Expired", &to(&["203.0.113.5"])), Kind::Clock);
        assert_eq!(kind("invalid peer certificate: NotValidYet", &to(&["203.0.113.5"])), Kind::Clock);
    }

    #[test]
    fn a_cut_connection_isnt_a_dns_problem() {
        for cause in [
            "error sending request: connection reset by peer (os error 104)",
            "An existing connection was forcibly closed by the remote host. (os error 10054)",
            "peer closed connection without sending TLS close_notify",
            "unexpected EOF during handshake",
        ] {
            let p = explain("scbl.jdevwebb.net", cause, &to(&["203.0.113.5"]));
            assert_eq!(p.kind, Kind::Cut, "{cause}");
            assert!(p.fix.contains("VPN"));
        }
    }

    #[test]
    fn refused_and_timeouts() {
        assert_eq!(kind("Connection refused (os error 111)", &to(&["203.0.113.5"])), Kind::Refused);
        assert_eq!(kind("operation timed out", &to(&["203.0.113.5"])), Kind::TimedOut);
        assert_eq!(kind("something odd", &to(&["203.0.113.5"])), Kind::Other);
    }

    #[test]
    fn an_answer_that_isnt_ours() {
        let p = not_ours("scbl-coord.jdevwebb.net", "a redirect to http://block.example/");
        assert_eq!(p.kind, Kind::NotOurs);
        assert!(p.title.contains("isn't ours") && p.why.contains("a redirect to http://block.example/"));
    }

    /// The words this build's HTTP library really gives (captured against badssl.com and local
    /// ports), not the ones guessed.
    #[test]
    fn the_libraries_own_words() {
        let up = to(&["203.0.113.5"]);
        let wrong = "error sending request for url (https://x/): client error (Connect): invalid peer certificate: certificate not valid for name \"x\"; certificate is only valid for DnsName(\"*.badssl.com\")";
        assert_eq!(kind(wrong, &up), Kind::WrongCertificate);
        let issuer = "error sending request for url (https://x/): client error (Connect): invalid peer certificate: UnknownIssuer";
        assert_eq!(kind(issuer, &up), Kind::WrongCertificate);
        let expired = "client error (Connect): invalid peer certificate: certificate expired: verification time 1796323251 (UNIX), but certificate is not valid after 1428883199 (367440052 seconds ago)";
        assert_eq!(kind(expired, &up), Kind::Clock);
        let dns = "client error (Connect): dns error: failed to lookup address information: No address associated with hostname";
        assert_eq!(kind(dns, &up), Kind::NoName);
        assert_eq!(kind("client error (Connect): tcp connect error: Connection refused (os error 111)", &up), Kind::Refused);
        assert_eq!(kind("error sending request for url (https://x/): operation timed out", &up), Kind::TimedOut);
    }

    #[test]
    fn a_literal_address_resolves_to_itself() {
        assert_eq!(resolve("203.0.113.5"), to(&["203.0.113.5"]));
    }
}
