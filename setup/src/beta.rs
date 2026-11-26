//! The beta programme's requests to the coordinator (0.5.7, BP3), signed with the player's
//! identity: what the launcher sends and reads. The coordinator's side is `coordinator::beta`.

use serde::Deserialize;
use serde::Serialize;

/// The host name a coordinator's address signs for.
fn host_of(coordinator: &str) -> String {
    url::Url::parse(coordinator.trim()).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default()
}

fn base(coordinator: &str) -> String {
    coordinator.trim().trim_end_matches('/').to_string()
}

/// The address of `GET /v1/beta` at `coordinator`, signed with `identity` at `time`.
pub fn status_url(coordinator: &str, identity: &identity::Identity, time: i64) -> String {
    let base = format!("{}/v1/beta", base(coordinator));
    let Ok(mut url) = url::Url::parse(&base) else { return base };
    let host = host_of(coordinator);
    url.query_pairs_mut()
        .append_pair("identity", &identity.global_id())
        .append_pair("time", &time.to_string())
        .append_pair("signature", &identity.sign(&identity::beta_read_message(&host, time)));
    url.into()
}

/// The request form (the coordinator's `beta::Answers`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answers {
    pub why: String,
    /// `dx11` or `dx9`.
    pub dx: String,
    /// `windows` or `linux`.
    pub os: String,
    pub region: String,
    pub times: Vec<String>,
    pub contact: String,
    pub terms: bool,
    pub credit: bool,
}

/// The longest "why".
pub const MAX_WHY: usize = 500;
/// The times of day a player may say they play.
pub const TIMES: [(&str, &str); 5] = [
    ("morning", "Mornings"),
    ("afternoon", "Afternoons"),
    ("evening", "Evenings"),
    ("night", "Nights"),
    ("weekend", "Weekends"),
];

impl Answers {
    /// Why the form can't be sent yet, in the player's words.
    pub fn check(&self) -> Result<(), &'static str> {
        if self.why.trim().is_empty() {
            return Err("Say why you'd like to test.");
        }
        if self.why.chars().count() > MAX_WHY {
            return Err("At most 500 characters, please.");
        }
        if !self.terms {
            return Err("Agree to the terms to ask.");
        }
        Ok(())
    }
}

/// The body and path of a request to join `programme` (`POST /v1/beta/<programme>/request`).
pub fn request_body(coordinator: &str, identity: &identity::Identity, programme: &str, answers: &Answers, time: i64) -> (String, serde_json::Value) {
    let answers = serde_json::to_string(answers).unwrap_or_default();
    let host = host_of(coordinator);
    let body = serde_json::json!({
        "identity": identity.global_id(),
        "time": time,
        "answers": answers,
        "signature": identity.sign(&identity::beta_request_message(&host, time, programme, &answers)),
    });
    (format!("{}/v1/beta/{programme}/request", base(coordinator)), body)
}

/// The body and path of one of the player's own actions on `programme`: `withdraw`, `leave`,
/// `accept`, `away` (until `value`, Unix seconds; 0 clears it), `build` (the current build), or
/// `files` (download links for build `value`).
pub fn action_body(coordinator: &str, identity: &identity::Identity, programme: &str, action: &str, value: i64, time: i64) -> (String, serde_json::Value) {
    let host = host_of(coordinator);
    let signed_value = if matches!(action, "away" | "files" | "badge") {
        value.to_string()
    } else {
        String::new()
    };
    let body = serde_json::json!({
        "identity": identity.global_id(),
        "time": time,
        "value": value,
        "signature": identity.sign(&identity::beta_action_message(&host, time, programme, action, &signed_value)),
    });
    (format!("{}/v1/beta/{programme}/{action}", base(coordinator)), body)
}

/// The body and path of a member's feedback on `build` of `programme` (BP7: `POST
/// /v1/beta/<programme>/feedback`).
pub fn feedback_body(coordinator: &str, identity: &identity::Identity, programme: &str, build: i64, text: &str, time: i64) -> (String, serde_json::Value) {
    let host = host_of(coordinator);
    let body = serde_json::json!({
        "identity": identity.global_id(),
        "time": time,
        "value": build,
        "text": text,
        "signature": identity.sign(&identity::beta_feedback_message(&host, time, programme, build, text)),
    });
    (format!("{}/v1/beta/{programme}/feedback", base(coordinator)), body)
}

/// The body and path of a member's action carrying text (BP16): `check` (value: the item, text:
/// works, broken or untried), or a lead tester's `issue` or `item` (text: its JSON).
pub fn payload_body(coordinator: &str, identity: &identity::Identity, programme: &str, action: &str, value: i64, text: &str, time: i64) -> (String, serde_json::Value) {
    let host = host_of(coordinator);
    let body = serde_json::json!({
        "identity": identity.global_id(),
        "time": time,
        "value": value,
        "text": text,
        "signature": identity.sign(&identity::beta_payload_message(&host, time, programme, action, value, text)),
    });
    (format!("{}/v1/beta/{programme}/{action}", base(coordinator)), body)
}

/// The longest feedback.
pub const MAX_FEEDBACK: usize = 2000;

/// The player's betas, as `GET /v1/beta` answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub programmes: Vec<Programme>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Programme {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// open, closed or ended.
    pub state: String,
    #[serde(default)]
    pub request: Option<Request>,
    #[serde(default)]
    pub member: Option<Member>,
    /// An active member's testing (BP16): the current build's known issues and checklist.
    #[serde(default)]
    pub testing: Option<Testing>,
    /// An active member's playtests to come (BP12).
    #[serde(default)]
    pub playtests: Vec<Playtest>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Playtest {
    pub id: i64,
    pub starts_at: i64,
    pub minutes: i64,
    #[serde(default)]
    pub about: String,
    #[serde(default)]
    pub what: String,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub cancel_reason: String,
    /// Under way now.
    #[serde(default)]
    pub now: bool,
    /// coming, maybe or cant; none yet.
    #[serde(default)]
    pub mine: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Testing {
    #[serde(default)]
    pub build: i64,
    #[serde(default)]
    pub lead: bool,
    /// Wears the tester badge (BP22).
    #[serde(default)]
    pub badge: bool,
    #[serde(default)]
    pub issues: Vec<Issue>,
    #[serde(default)]
    pub checklist: Vec<Item>,
    /// Their bug reports an admin linked to a known issue.
    #[serde(default)]
    pub linked: Vec<Linked>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Issue {
    pub id: i64,
    pub title: String,
    #[serde(default)]
    pub workaround: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Item {
    pub id: i64,
    pub item: String,
    /// works, broken, untried, or none yet.
    #[serde(default)]
    pub mine: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Linked {
    pub text: String,
    pub issue: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Request {
    /// pending, approved, waiting, offered, declined, withdrawn, lapsed.
    pub state: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub at: i64,
    #[serde(default)]
    pub place: Option<i64>,
    #[serde(default)]
    pub offered_until: Option<i64>,
    #[serde(default)]
    pub ask_again_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Member {
    /// active, paused, left, removed.
    pub state: String,
    #[serde(default)]
    pub since: i64,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub pause_at: Option<i64>,
    #[serde(default)]
    pub away_until: Option<i64>,
}

impl Programme {
    /// An active member: beta mode is theirs.
    pub fn active(&self) -> bool {
        self.member.as_ref().is_some_and(|m| m.state == "active")
    }

    /// May ask to join now: open, not a member, no request in, not removed, not waiting out a
    /// decline.
    pub fn may_ask(&self, now: i64) -> bool {
        self.state == "open"
            && !self.member.as_ref().is_some_and(|m| matches!(m.state.as_str(), "active" | "removed"))
            && !self.request.as_ref().is_some_and(|r| matches!(r.state.as_str(), "pending" | "waiting" | "offered"))
            && !self.request.as_ref().and_then(|r| r.ask_again_at).is_some_and(|t| t > now)
    }

    /// Where the player stands, in a line.
    pub fn standing(&self, now: i64) -> String {
        if let Some(m) = &self.member {
            return match m.state.as_str() {
                "active" if m.pause_at.is_some() => "You're in. Play on its test server soon, or your place is paused.".into(),
                "active" => "You're in.".into(),
                "paused" => format!("Your place is paused{}. Ask to come back below.", reason(&m.reason)),
                "removed" => format!("You were removed from this beta{}.", reason(&m.reason)),
                _ => "You left this beta.".into(),
            };
        }
        match &self.request {
            Some(r) => match r.state.as_str() {
                "pending" => "Your request is in: the admins will answer it.".into(),
                "waiting" => format!("Approved: you're number {} in line for a place.", r.place.unwrap_or(1)),
                "offered" => "A place is yours if you take it.".into(),
                "declined" if r.ask_again_at.is_some_and(|t| t > now) => format!("Declined{}. You can ask again in 30 days.", reason(&r.reason)),
                "declined" => format!("Declined{}.", reason(&r.reason)),
                "lapsed" => "The place offered wasn't taken in time.".into(),
                _ => String::new(),
            },
            None => String::new(),
        }
    }
}

fn reason(r: &str) -> String {
    if r.trim().is_empty() {
        String::new()
    } else {
        format!(": {}", r.trim())
    }
}

/// A member's current build, as `POST /v1/beta/<programme>/build` answers: the manifest exactly as
/// signed, and the signature.
#[derive(Debug, Clone, Deserialize)]
pub struct Build {
    pub build: i64,
    pub manifest: String,
    pub signature: String,
    /// Builds pulled or retired (BP17): the launcher goes back from one of them to this build.
    #[serde(default)]
    pub pulled: Vec<i64>,
}

/// Download links for a build's files.
#[derive(Debug, Clone, Deserialize)]
pub struct Files {
    pub build: i64,
    pub files: Vec<Link>,
    /// BP23: when the build has files with a mark slot, the member's manifest (exactly as
    /// signed with the coordinator's watermark key) naming their marked copies, and its signature.
    #[serde(default)]
    pub member_manifest: Option<String>,
    #[serde(default)]
    pub member_signature: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Link {
    pub path: String,
    pub url: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_signed_as_the_coordinator_checks_them() {
        let me = identity::Identity::generate();
        let url = status_url("https://scbl.jdevwebb.net/", &me, 1000);
        assert!(url.starts_with("https://scbl.jdevwebb.net/v1/beta?identity="), "{url}");
        let answers = Answers {
            why: "I play nightly".into(),
            dx: "dx11".into(),
            os: "windows".into(),
            terms: true,
            ..Answers::default()
        };
        let (path, body) = request_body("https://scbl.jdevwebb.net", &me, "dedicated", &answers, 1000);
        assert_eq!(path, "https://scbl.jdevwebb.net/v1/beta/dedicated/request");
        let sent = body["answers"].as_str().unwrap();
        assert!(identity::verify(
            &me.global_id(),
            &identity::beta_request_message("scbl.jdevwebb.net", 1000, "dedicated", sent),
            body["signature"].as_str().unwrap()
        ));
        let (path, body) = action_body("https://scbl.jdevwebb.net", &me, "dedicated", "files", 3, 1000);
        assert!(path.ends_with("/v1/beta/dedicated/files"));
        assert!(identity::verify(
            &me.global_id(),
            &identity::beta_action_message("scbl.jdevwebb.net", 1000, "dedicated", "files", "3"),
            body["signature"].as_str().unwrap()
        ));
    }

    #[test]
    fn where_the_player_stands() {
        let mut p = Programme {
            id: "dedicated".into(),
            name: "Dedicated host".into(),
            state: "open".into(),
            ..Programme::default()
        };
        assert!(p.may_ask(0) && !p.active());
        p.request = Some(Request {
            state: "waiting".into(),
            place: Some(2),
            ..Request::default()
        });
        assert!(!p.may_ask(0));
        assert!(p.standing(0).contains("number 2 in line"));
        p.request = Some(Request {
            state: "declined".into(),
            reason: "Full".into(),
            ask_again_at: Some(100),
            ..Request::default()
        });
        assert!(!p.may_ask(50) && p.may_ask(150));
        assert!(p.standing(50).contains("Declined: Full"));
        p.member = Some(Member {
            state: "active".into(),
            ..Member::default()
        });
        assert!(p.active() && !p.may_ask(150));
    }
}
