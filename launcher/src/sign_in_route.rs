//! Signing in through the nearest relay (0.5.5's SR). Since the community network became one
//! matchmaking server (0.5.0), some players' routes to it lose the replies: the game's calls time
//! out and it can't go online, where the old regional server near them worked (Ghost_Leader on
//! eu1 through 0.4.7, on ca1 in 0.5.3). On those networks the game's sign-in, its secure service
//! and the API go through the nearest relay, which passes them on to the matchmaking server.
//!
//! The add-on notices (`hooks_config::VIA_RELAY_FILE`, written when its calls keep losing their
//! answers); from the next start this network signs in through the relay for [`FRESH`]. Or the
//! player chooses it for every network (Settings › Network). Only with a relay that says it can
//! (`relay-sign-in` in its `/api/info`).

/// How long a network keeps signing in through the relay after the game found it needed to.
pub const FRESH: i64 = 7 * 24 * 3600;
/// The most networks kept.
const MAX_KEPT: usize = 16;

/// What the player is told when the game signs in through the relay.
pub const NOTICE: &str = "Your connection to the server kept losing its answers, so the game signs in through the relay near you instead.";
pub const NOTICE_CHOSEN: &str = "The game signs in through the relay near you, as set in Settings › Network.";
pub const NOTICE_UNREACHABLE: &str = "The server doesn't answer from here, but the relay near you does, so the game signs in through it.";

/// Servers (host names) that didn't answer the launcher's ping while their relay did: until one
/// answers again, this run of the launcher signs in to it through the relay. Not kept: a
/// server that's down for everyone shouldn't send this PC through the relay for a week. Without
/// it, a player whose route to the matchmaking server fails altogether was stopped at "Server not
/// answering" and the game never ran to find it needed the relay.
static UNREACHABLE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Whether `server` answered the launcher's ping just now (its relay answering either way).
pub fn server_answered(server: &str, answered: bool) {
    let server = server.to_ascii_lowercase();
    let mut list = UNREACHABLE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    list.retain(|s| *s != server);
    if !answered {
        list.push(server);
    }
}

/// Whether `server` didn't answer from here while its relay did.
pub fn unreachable(server: &str) -> bool {
    let server = server.to_ascii_lowercase();
    UNREACHABLE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|s| *s == server)
}

/// The names this PC's lookup can give `network`: every alias of the current network (the
/// hardware-address and address forms), or just `network` when it's another network's name.
fn network_names(network: &str) -> Vec<String> {
    let ids = portmap::network_ids();
    if ids.iter().any(|n| n == network) {
        ids
    } else {
        vec![network.to_string()]
    }
}

/// Whether the stored `stored` name and `network` name are the same network, given `names`
/// (the aliases the launcher knows for `network`).
fn same_network_name(stored: &str, network: &str, names: &[String]) -> bool {
    stored == network || portmap::same_network(&[stored.to_string()], names)
}

/// Adds or refreshes `network` in `list`, the oldest going past [`MAX_KEPT`]. Any entry naming
/// the same network under another alias (a saved `"gw …"` when ARP now gives `"mac …"`) is
/// replaced, not kept beside it.
fn remember_with(list: &mut Vec<(String, i64)>, network: &str, names: &[String], at: i64) {
    list.retain(|(n, _)| !same_network_name(n, network, names));
    list.push((network.to_string(), at));
    list.sort_by_key(|(_, at)| *at);
    while list.len() > MAX_KEPT {
        list.remove(0);
    }
}

/// [`remember_with`] for the current network.
pub fn remember(list: &mut Vec<(String, i64)>, network: &str, at: i64) {
    let names = network_names(network);
    remember_with(list, network, &names, at);
}

/// [`found`], with the aliases the launcher knows for `network`.
fn found_in(list: &[(String, i64)], network: &str, names: &[String], now: i64) -> bool {
    list.iter().any(|(n, at)| now - at < FRESH && same_network_name(n, network, names))
}

/// Whether `network` signs in through the relay at `now`.
pub fn found(list: &[(String, i64)], network: &str, now: i64) -> bool {
    let names = network_names(network);
    found_in(list, network, &names, now)
}

/// Why the game should sign in through the relay this start, if it should: the player chose it,
/// the game found it needed to on the network this PC is on (its finding taken first), or
/// `server` doesn't answer from here while its relay does.
pub fn wanted(game_dir: &std::path::Path, server: &str) -> Option<&'static str> {
    if crate::prefs::Prefs::sign_in_via_relay() {
        return Some(NOTICE_CHOSEN);
    }
    let network = crate::reach::here();
    if let Some(network) = &network {
        take_game_finding(game_dir, network);
        if found(&crate::prefs::Prefs::via_relay_networks(), network, identity::now()) {
            return Some(NOTICE);
        }
    }
    unreachable(server).then_some(NOTICE_UNREACHABLE)
}

/// Whether this network signs in through the relay, from what's kept (no file read): the player
/// chose it, or the game found it needed to here.
pub fn kept_or_chosen() -> bool {
    crate::prefs::Prefs::sign_in_via_relay() || crate::reach::here().is_some_and(|network| found(&crate::prefs::Prefs::via_relay_networks(), &network, identity::now()))
}

/// Takes the add-on's finding for the network this PC is on now: the launcher's own calls (its
/// account check, friends) go through the relay from its first screen, not only once the game
/// starts. A player whose route to the matchmaking server loses its answers would otherwise be
/// stopped at "Server not answering" before the relay could help.
pub fn take_finding(game_dir: &std::path::Path) {
    if let Some(network) = crate::reach::here() {
        take_game_finding(game_dir, &network);
    }
}

/// Whether the add-on's finding made at `at` is taken for `network` at `now`: once, for one
/// network. A finding from an add-on before 0.5.9's F4 says nothing of its network, so it's taken
/// for the network the launcher first read it on, and a finding already kept for one network (the
/// same `at`) isn't the next network's too: before 0.5.9 a PC that moved within the week went on
/// through the relay on every new network it met (0.5.9's F4, from Santhosh_7487's logs). Nor is
/// one taken when it's past [`FRESH`] (nothing would come of it), or older than what `network`
/// has kept. Kept lists from before this need nothing: each entry already names its network, and
/// a finding the old launcher copied onto other networks lapses within [`FRESH`].
fn takes_with(list: &[(String, i64)], network: &str, names: &[String], at: i64, now: i64) -> bool {
    if now - at >= FRESH {
        return false;
    }
    let same = |n: &str| same_network_name(n, network, names);
    // The same finding (the same time) already kept for another network isn't taken again.
    if list.iter().any(|(n, kept)| *kept == at && !same(n)) {
        return false;
    }
    // This network's own newer finding, or the same one already under its current name: no.
    // A same-time entry under another alias (the old "gw …" name) is let through so `remember`
    // can upgrade it to the "mac …" name when ARP now succeeds.
    !list.iter().any(|(n, kept)| same(n) && (*kept > at || (*kept == at && n == network)))
}

/// [`takes_with`] for the current network aliases.
fn takes(list: &[(String, i64)], network: &str, at: i64, now: i64) -> bool {
    let names = network_names(network);
    takes_with(list, network, &names, at, now)
}

/// The network a finding is credited to, by the name the launcher looks it up by. `recorded` is
/// what the add-on named ([`hooks_config::ViaRelayFound::networks`]); `here` is the network the
/// launcher reads it on ([`crate::reach::here`]) and `here_names` every name it has
/// ([`portmap::network_ids`], `here` among them). The two may name one network differently (the
/// hardware-address form or, when an ARP lookup failed, the address form), so they're matched by
/// [`portmap::same_network`], and a match is credited to `here`, the name [`found`] is asked with.
/// Nothing recorded (an add-on from before 0.5.9's F4, or one that couldn't name its network):
/// `here`, as before (the PC rarely changes networks between the game closing and the launcher
/// reading this). Recorded names that don't match: the finding is another network's, and goes
/// to the first of them, the one `network_id` gave there, which is what the launcher looks up
/// when back on it; never to `here`, which the game didn't find it on (0.5.9's F4).
fn credited_to<'a>(recorded: &'a [String], here: &'a str, here_names: &[String]) -> &'a str {
    match recorded.first() {
        Some(first) if !portmap::same_network(recorded, here_names) => first.as_str(),
        _ => here,
    }
}

/// The add-on's finding, kept for the network it was found on ([`credited_to`]) when it's newer
/// than what's kept and no other network took it ([`takes`]). `network` is the one this PC is on
/// now; a finding made on another one is kept for that one, and doesn't send this one through the
/// relay.
fn take_game_finding(game_dir: &std::path::Path, network: &str) {
    let Ok(text) = std::fs::read_to_string(game_dir.join(hooks_config::VIA_RELAY_FILE)) else {
        return;
    };
    let Ok(f) = serde_json::from_str::<hooks_config::ViaRelayFound>(&text) else { return };
    let mut here_names = portmap::network_ids();
    if !here_names.iter().any(|n| n == network) {
        here_names.insert(0, network.to_string());
    }
    let target = credited_to(&f.networks, network, &here_names);
    if !takes(&crate::prefs::Prefs::via_relay_networks(), target, f.at, identity::now()) {
        return;
    }
    if target == network {
        tracing::info!("This network, as the game found it: {}; signing in through the nearest relay", f.why);
    } else {
        tracing::info!(
            "Another network, as the game found it there: {}; it signs in through the nearest relay when this PC is back on it",
            f.why
        );
    }
    crate::prefs::Prefs::remember_via_relay(target, f.at);
}

/// Whether the relay at `host` passes sign-in on (`relay-sign-in` in its `/api/info`).
pub fn relay_can(host: &str) -> bool {
    setup::server_info::fetch(host, std::time::Duration::from_secs(3)).is_some_and(|i| i.features.iter().any(|f| f == "relay-sign-in"))
}

/// The tunnel through relay `relay_host` (its helper on `relay_port`) to `server`'s sign-in and
/// secure service on `login` and `secure`.
pub fn tunnel(server: &str, login: u16, secure: u16, relay_host: &str, relay_port: u16) -> hooks_config::Tunnel {
    hooks_config::Tunnel {
        host: server.to_string(),
        login,
        secure,
        helper: relay_port,
        via: Some(relay_host.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_that_doesnt_answer_goes_through_the_relay_until_it_does() {
        let server = "mm-unreachable.example";
        assert!(!unreachable(server));
        server_answered(server, false);
        assert!(unreachable("MM-Unreachable.example"), "by its host name, any case");
        assert!(!unreachable("other.example"), "only that server");
        server_answered(server, true);
        assert!(!unreachable(server), "it answers again");
    }

    #[test]
    fn a_network_signs_in_through_the_relay_for_a_week() {
        let mut list = Vec::new();
        remember(&mut list, "gw-a", 1000);
        assert!(found(&list, "gw-a", 1000 + FRESH - 1));
        assert!(!found(&list, "gw-a", 1000 + FRESH), "a week on, it's tried directly again");
        assert!(!found(&list, "gw-b", 1000), "only that network");
        remember(&mut list, "gw-a", 5000);
        assert_eq!(list, vec![("gw-a".to_string(), 5000)], "refreshed, not doubled");
        for i in 0..20 {
            remember(&mut list, &format!("gw-{i}"), 6000 + i);
        }
        assert_eq!(list.len(), MAX_KEPT);
    }

    #[test]
    fn the_games_finding_is_taken_for_the_network_it_was_read_on_only() {
        let now = 100_000;
        let at = now - 60;
        assert!(takes(&[], "gw-a", at, now), "a new finding, nothing kept");
        let mut list = Vec::new();
        remember(&mut list, "gw-a", at);
        assert!(!takes(&list, "gw-a", at, now), "already kept for this network");
        assert!(!takes(&list, "gw-b", at, now), "taken on another network: not this one's too");
        assert!(takes(&list, "gw-b", at + 30, now), "a newer finding, made on this one");
        assert!(takes(&list, "gw-a", at + 30, now), "a newer finding on the same network refreshes it");
        remember(&mut list, "gw-a", at + 30);
        assert!(!takes(&list, "gw-a", at, now), "older than what this network kept");
        assert!(!takes(&[], "gw-a", now - FRESH, now), "a week old: nothing would come of it");
        // A list kept by a launcher before this (the same finding copied onto two networks):
        // still read, and the finding goes to no third one.
        let old = vec![("gw-a".to_string(), at), ("gw-b".to_string(), at)];
        assert!(found(&old, "gw-b", now), "kept entries still hold until they lapse");
        assert!(!takes(&old, "gw-c", at, now));
    }

    #[test]
    fn the_games_finding_goes_to_the_network_it_names() {
        let names = |l: &[&str]| l.iter().map(|n| (*n).to_string()).collect::<Vec<_>>();
        let a = names(&["mac aa:aa:aa:aa:aa:aa", "gw 192.168.1.1"]);
        let a_gw = names(&["gw 192.168.1.1"]);
        let b = names(&["mac bb:bb:bb:bb:bb:bb", "gw 192.168.1.1"]);
        // On the network the game found it on, by either name: credited to the launcher's own name
        // for it, whichever form the add-on or the launcher got.
        assert_eq!(credited_to(&a, "mac aa:aa:aa:aa:aa:aa", &a), "mac aa:aa:aa:aa:aa:aa");
        assert_eq!(credited_to(&a, "gw 192.168.1.1", &a_gw), "gw 192.168.1.1", "the launcher's ARP lookup failed");
        assert_eq!(credited_to(&a_gw, "mac aa:aa:aa:aa:aa:aa", &a), "mac aa:aa:aa:aa:aa:aa", "the add-on's ARP lookup failed");
        // The PC moved from a, where the game found it, to b (another router on the same address)
        // before the launcher read it: a's, by the name the launcher gives a, not b's.
        assert_eq!(credited_to(&a, "mac bb:bb:bb:bb:bb:bb", &b), "mac aa:aa:aa:aa:aa:aa");
        let c = names(&["mac cc:cc:cc:cc:cc:cc", "gw 10.0.0.1"]);
        assert_eq!(credited_to(&a_gw, "mac cc:cc:cc:cc:cc:cc", &c), "gw 192.168.1.1", "only the address form recorded");
        let mut list: Vec<(String, i64)> = Vec::new();
        let target = credited_to(&a, "mac bb:bb:bb:bb:bb:bb", &b);
        assert!(takes(&list, target, 1000, 2000));
        remember(&mut list, target, 1000);
        assert!(
            found_on(&list, "mac aa:aa:aa:aa:aa:aa") && !found_on(&list, "mac bb:bb:bb:bb:bb:bb"),
            "b isn't sent through the relay"
        );
        assert!(!takes(&list, credited_to(&a, "mac aa:aa:aa:aa:aa:aa", &a), 1000, 2000), "back on a: already kept, once");
        // From an add-on before 0.5.9's F4, or one that couldn't name its network: the one it's read on.
        assert_eq!(credited_to(&[], "mac bb:bb:bb:bb:bb:bb", &b), "mac bb:bb:bb:bb:bb:bb");
    }

    fn found_on(list: &[(String, i64)], network: &str) -> bool {
        found(list, network, 2000)
    }

    /// A `"gw …"` entry saved while ARP failed still names the same network when ARP now gives
    /// its `"mac …"` name; the same finding upgrades the stored name rather than being refused.
    #[test]
    fn a_saved_gateway_name_matches_the_arp_name_and_is_upgraded() {
        let names = vec!["mac aa:aa:aa:aa:aa:aa".to_string(), "gw 192.168.1.1".to_string()];
        let saved = vec![("gw 192.168.1.1".to_string(), 1000)];
        assert!(found_in(&saved, "mac aa:aa:aa:aa:aa:aa", &names, 2000));
        // Two different known hardware addresses are still two networks.
        let other = vec!["mac bb:bb:bb:bb:bb:bb".to_string(), "gw 192.168.1.1".to_string()];
        let saved_mac = vec![("mac aa:aa:aa:aa:aa:aa".to_string(), 1000)];
        assert!(!found_in(&saved_mac, "mac bb:bb:bb:bb:bb:bb", &other, 2000));
        // The same finding (same time) upgrades gw -> mac; remember replaces the old name.
        assert!(takes_with(&saved, "mac aa:aa:aa:aa:aa:aa", &names, 1000, 2000));
        let mut list = saved.clone();
        remember_with(&mut list, "mac aa:aa:aa:aa:aa:aa", &names, 1000);
        assert_eq!(list, vec![("mac aa:aa:aa:aa:aa:aa".to_string(), 1000)]);
        assert!(!takes_with(&list, "mac aa:aa:aa:aa:aa:aa", &names, 1000, 2000), "already kept under the new name");
        assert!(!takes_with(&saved, "mac aa:aa:aa:aa:aa:aa", &names, 900, 2000), "newer kept: an older finding isn't taken");
        // The same finding already taken for another network isn't taken here too.
        let other_saved = vec![("mac bb:bb:bb:bb:bb:bb".to_string(), 1000)];
        assert!(!takes_with(&other_saved, "mac aa:aa:aa:aa:aa:aa", &names, 1000, 2000));
    }

    #[test]
    fn the_tunnel_ends_at_the_relay_and_signs_in_to_the_server() {
        let t = tunnel("scbl.example.net", 21126, 21127, "de1.example.net", 21128);
        assert_eq!(
            (t.host.as_str(), t.login, t.secure, t.helper, t.via.as_deref()),
            ("scbl.example.net", 21126, 21127, 21128, Some("de1.example.net"))
        );
    }
}
