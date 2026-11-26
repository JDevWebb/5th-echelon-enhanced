//! The admin UI's Beta page (0.5.7, `crate::beta`, BP2): programmes, the requests to join them,
//! and their members. Every change goes to the audit log.
//!
//! * `GET /api/beta`: the programmes, each with its counts.
//! * `POST /api/beta/programmes` `{id, name, description, state, capacity, server_id}`: creates or
//!   changes one (an id stays once made).
//! * `GET /api/beta/<programme>/requests?state=`: its requests (all, or in one state), oldest
//!   first, with the form's answers.
//! * `POST /api/beta/requests/<id>` `{approve, reason}`: approves (a member now, or in line when
//!   the programme is full) or declines (the reason is shown to the player) a pending request.
//! * `GET /api/beta/<programme>/members`: its members.
//! * `POST /api/beta/<programme>/members/<identity>` `{state, reason}`: `active`, `paused` or
//!   `removed` (with a reason the player sees).
//! * `GET /api/beta/<programme>/builds`: its builds, with their downloads (BP4).
//! * `POST /api/beta/<programme>/builds` `{manifest, signature}`: publishes one (signed with the
//!   beta key; a higher build than any before).
//! * `POST /api/beta/<programme>/builds/<build>` `{retired}`: retires one, or hands it out again.
//! * `POST /api/beta/<programme>/trace` `{mark}`: who a leaked file's mark names (BP23).
//! * `GET /api/beta/<programme>/testing`: known issues, checklists with coverage, after-match
//!   answers per build (BP15, BP16); `POST /api/beta/<programme>/issues` `{id?, build, title,
//!   workaround, status}` and `.../checklist` `{id?, build, item, remove}` edit them;
//!   `POST .../members/<identity>/lead` `{lead}` makes a lead tester.
//! * `POST /api/beta/<programme>/switches` `{switches: {name: value}}`: its test server's
//!   switches (BP18).
//! * `GET /api/beta/<programme>/feedback?state=`: members' feedback (BP7), newest first.
//! * `POST /api/beta/feedback/<id>` `{state, answer}`: answers it (in the player's Support
//!   conversation) or marks it open or resolved.

use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use axum::Extension;
use axum::Json;
use axum::Router;
use serde::Deserialize;
use serde_json::json;

use super::fail;
use super::internal;
use super::live::Event;
use super::ok;
use super::Client;
use super::Shared;
use crate::beta;
use crate::reports::printable;

pub(super) fn routes() -> Router<Shared> {
    Router::new()
        .route("/beta", get(overview))
        .route("/beta/programmes", post(save_programme))
        .route("/beta/requests/{id}", post(decide))
        .route("/beta/{programme}/requests", get(requests))
        .route("/beta/{programme}/members", get(members))
        .route("/beta/{programme}/members/{identity}", post(set_member))
        .route("/beta/{programme}/builds", get(builds).post(publish))
        .route("/beta/{programme}/builds/{build}", post(retire))
        .route("/beta/{programme}/trace", post(trace))
        .route("/beta/{programme}/feedback", get(feedback))
        .route("/beta/feedback/{id}", post(handle_feedback))
        .route("/beta/{programme}/switches", post(set_switches))
        .route("/beta/{programme}/testing", get(testing))
        .route("/beta/{programme}/issues", post(save_issue))
        .route("/beta/{programme}/checklist", post(save_item))
        .route("/beta/{programme}/members/{identity}/lead", post(set_lead))
        .route("/beta/{programme}/playtests", get(playtests).post(save_playtest))
        .route("/beta/{programme}/playtests/{id}/cancel", post(cancel_playtest))
        .route("/beta/{programme}/discord", post(set_discord))
        .route("/beta/{programme}/health", get(health))
        .route("/beta/{programme}/credits", get(credits))
        .route("/beta/{programme}/rules", post(set_rules))
        .route("/beta/{programme}/builds/{build}/rollout", post(set_rollout))
}

/// Each build's health (BP17), newest first, each beside the build before.
async fn health(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.beta_health(&programme, identity::now()).await.map_or_else(internal, |h| ok(json!({ "builds": h })))
}

#[derive(Deserialize)]
struct Rules {
    /// None: no automatic pull.
    #[serde(default)]
    pull_rule: Option<crate::beta_health::PullRule>,
    #[serde(default = "a_day")]
    rollout_hours: i64,
}

fn a_day() -> i64 {
    24
}

/// Sets the programme's pull rule and how long a staged build waits (BP17). Audited.
async fn set_rules(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>, Json(r): Json<Rules>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if r.pull_rule
        .is_some_and(|p| !(p.crashes_per_10h > 0.0 && p.after_hours > 0.0 && p.crashes_per_10h < 1000.0 && p.after_hours < 1000.0))
        || !(1..=720).contains(&r.rollout_hours)
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "A pull rule of crashes per 10 h and the hours first played (both above 0), and a rollout of 1 to 720 hours.",
        );
    }
    match c.beta_set_rules(&programme, r.pull_rule, r.rollout_hours).await {
        Ok(true) => {
            let rule = r.pull_rule.map_or("none".to_string(), |p| {
                format!("more than {} crashes per 10 h after {} h", p.crashes_per_10h, p.after_hours)
            });
            c.audit(
                &s.username,
                Some(&client),
                "beta: pull rule set",
                &format!("{programme}: {rule}; staged builds go to everyone after {} h", r.rollout_hours),
            )
            .await;
            c.publish(Event::Beta);
            ok(json!({ "pull_rule": r.pull_rule, "rollout_hours": r.rollout_hours }))
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "No such beta."),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct Rollout {
    #[serde(default = "everyone")]
    share: i64,
    #[serde(default)]
    cohort: Option<crate::beta_health::Cohort>,
}

fn everyone() -> i64 {
    100
}

/// Sets a build's staged share and cohort (BP17). Audited.
async fn set_rollout(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path((programme, build)): Path<(String, i64)>,
    Json(r): Json<Rollout>,
) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !(1..=100).contains(&r.share) {
        return fail(StatusCode::BAD_REQUEST, "A share of 1 to 100 percent.");
    }
    let cohort = r.cohort.filter(|c| c.dx.is_some() || c.os.is_some() || !c.members.is_empty());
    if let Some(Err(why)) = cohort.as_ref().map(crate::beta_health::Cohort::check) {
        return fail(StatusCode::BAD_REQUEST, why);
    }
    match c.beta_set_rollout(&programme, build, r.share, cohort.as_ref()).await {
        Ok(true) => {
            c.audit(
                &s.username,
                Some(&client),
                "beta: build rollout set",
                &format!("{programme} build {build}: {}%{}", r.share, if cohort.is_some() { ", a cohort" } else { "" }),
            )
            .await;
            c.publish(Event::Beta);
            ok(json!({ "share": r.share }))
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "No such build."),
        Err(e) => internal(e),
    }
}

/// The programme's known issues, checklists with coverage, and after-match answers (BP15, BP16).
async fn testing(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.beta_testing_view(&programme).await.map_or_else(internal, ok)
}

async fn save_issue(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path(programme): Path<String>,
    Json(e): Json<crate::beta_tests::IssueEdit>,
) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Err(why) = e.check() {
        return fail(StatusCode::BAD_REQUEST, why);
    }
    match c.beta_issue_save(&programme, &e, &s.username, identity::now()).await {
        Ok(Some(id)) => {
            c.audit(
                &s.username,
                Some(&client),
                "beta: known issue saved",
                &format!("{programme}: {} ({})", e.title.trim(), e.status),
            )
            .await;
            if e.id.is_none() {
                let fix = if e.workaround.trim().is_empty() {
                    String::new()
                } else {
                    format!(" Workaround: {}", e.workaround.trim())
                };
                c.beta_discord(&programme, format!("Known issue: {}.{fix}", e.title.trim())).await;
            }
            c.publish(Event::Beta);
            ok(json!({ "id": id }))
        }
        Ok(None) => fail(StatusCode::NOT_FOUND, "No such issue."),
        Err(e) => internal(e),
    }
}

async fn save_item(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path(programme): Path<String>,
    Json(e): Json<crate::beta_tests::ItemEdit>,
) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Err(why) = e.check() {
        return fail(StatusCode::BAD_REQUEST, why);
    }
    match c.beta_item_save(&programme, &e, &s.username, identity::now()).await {
        Ok(Some(id)) => {
            c.publish(Event::Beta);
            ok(json!({ "id": id }))
        }
        Ok(None) => fail(StatusCode::NOT_FOUND, "No such item."),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct Lead {
    lead: bool,
}

/// Makes a member a lead tester (BP16: they edit known issues and checklists from the launcher),
/// or not. Audited.
async fn set_lead(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path((programme, identity)): Path<(String, String)>,
    Json(l): Json<Lead>,
) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.beta_set_lead(&programme, &identity, l.lead).await {
        Ok(true) => {
            let what = if l.lead { "beta: lead tester made" } else { "beta: lead tester no longer" };
            c.audit(&s.username, Some(&client), what, &format!("{} in {programme}", identity::short(&identity))).await;
            c.publish(Event::Beta);
            ok(json!({ "lead": l.lead }))
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "No such member."),
        Err(e) => internal(e),
    }
}

/// Sets a programme's switches for its test server's host (BP18). Audited with what they are.
async fn set_switches(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path(programme): Path<String>,
    Json(v): Json<serde_json::Value>,
) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let switches = match beta::check_switches(&v["switches"]) {
        Ok(sw) => sw,
        Err(why) => return fail(StatusCode::BAD_REQUEST, why),
    };
    match c.beta_set_switches(&programme, &switches).await {
        Ok(true) => {
            c.audit(
                &s.username,
                Some(&client),
                "beta: switches set",
                &format!("{programme}: {}", serde_json::Value::Object(switches.clone())),
            )
            .await;
            c.publish(Event::Beta);
            ok(json!({ "switches": switches }))
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "No such beta."),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct FeedbackQuery {
    #[serde(default)]
    state: Option<String>,
}

/// A programme's feedback from its members (BP7).
async fn feedback(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>, Query(q): Query<FeedbackQuery>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.beta_feedback_list(&programme, q.state.as_deref().filter(|s| !s.is_empty()))
        .await
        .map_or_else(internal, ok)
}

#[derive(Deserialize)]
struct HandleFeedback {
    /// `open` or `resolved` (an answer makes it `answered`).
    #[serde(default)]
    state: String,
    /// An answer, sent to the player's Support conversation.
    #[serde(default)]
    answer: String,
    /// BP16: links it to a known issue (`0` unlinks); left out, the link stays.
    #[serde(default)]
    issue: Option<i64>,
}

async fn handle_feedback(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(id): Path<i64>, Json(h): Json<HandleFeedback>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Some(issue) = h.issue {
        return match c.beta_link_issue(id, (issue > 0).then_some(issue)).await {
            Ok(true) => {
                c.publish(Event::Beta);
                ok(json!({ "issue": issue }))
            }
            Ok(false) => fail(StatusCode::NOT_FOUND, "No such feedback, or the issue is another beta's."),
            Err(e) => internal(e),
        };
    }
    if h.answer.trim().is_empty() && !matches!(h.state.as_str(), "open" | "resolved") {
        return fail(StatusCode::BAD_REQUEST, "Answer it, or mark it open or resolved.");
    }
    if !printable(&h.answer, crate::support::MAX_TEXT, true) {
        return fail(StatusCode::BAD_REQUEST, "An answer of at most 2000 characters.");
    }
    match c.beta_feedback_handle(id, &h.state, &h.answer, &s.username, identity::now()).await {
        Ok(Some((_, _, state))) if state == "unanswerable" => fail(
            StatusCode::CONFLICT,
            "That player has no account on a member server any more: there's nowhere to answer them.",
        ),
        Ok(Some((programme, name, state))) => {
            c.audit(&s.username, Some(&client), &format!("beta: feedback {state}"), &format!("{name} in {programme}"))
                .await;
            c.publish(Event::Beta);
            ok(json!({ "state": state }))
        }
        Ok(None) => fail(StatusCode::NOT_FOUND, "No such feedback."),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct Trace {
    /// A leaked file's slot bytes, hex (the page reads them from the file).
    mark: String,
}

/// Who a leaked file was handed to (BP23): read from its mark. Audited.
async fn trace(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>, Json(t): Json<Trace>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.beta_trace(&programme, t.mark.trim()).await {
        Ok(found) => {
            let what = if found["found"] == true {
                format!("{} in {programme}", identity::short(found["identity"].as_str().unwrap_or_default()))
            } else {
                format!("{programme}: no member")
            };
            c.audit(&s.username, Some(&client), "beta: leaked file traced", &what).await;
            ok(found)
        }
        Err(e) => internal(e),
    }
}

async fn builds(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.beta_builds(&programme).await.map_or_else(internal, ok)
}

#[derive(Deserialize)]
struct Publish {
    /// The manifest exactly as signed.
    manifest: String,
    signature: String,
}

/// Publishes a build: the manifest exactly as `scripts/sign-release.sh --beta` signed it, and the
/// signature. Its files go in the betas' bucket beforehand, at `<programme>/<build>/<path>`.
async fn publish(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>, Json(p): Json<Publish>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.beta_publish(&programme, &p.manifest, &p.signature, &s.username, identity::now()).await {
        Ok(Ok(build)) => {
            c.audit(&s.username, Some(&client), "beta: build published", &format!("{programme} build {build}")).await;
            // BP20: the build and its notes on the beta's Discord.
            let notes = hooks_config::beta::parse(p.manifest.as_bytes()).map(|m| m.notes).unwrap_or_default();
            let notes = if notes.trim().is_empty() { String::new() } else { format!(": {}", notes.trim()) };
            c.beta_discord(&programme, format!("Build {build} is out{notes}")).await;
            c.publish(Event::Beta);
            ok(json!({ "build": build }))
        }
        Ok(Err(why)) => fail(StatusCode::BAD_REQUEST, &why),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct Retire {
    retired: bool,
}

async fn retire(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path((programme, build)): Path<(String, i64)>,
    Json(r): Json<Retire>,
) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.beta_retire(&programme, build, r.retired, identity::now()).await {
        Ok(true) => {
            let what = if r.retired { "beta: build retired" } else { "beta: build handed out again" };
            c.audit(&s.username, Some(&client), what, &format!("{programme} build {build}")).await;
            c.publish(Event::Beta);
            ok(json!({ "retired": r.retired }))
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "No such build."),
        Err(e) => internal(e),
    }
}

async fn overview(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.beta_overview().await.map_or_else(internal, ok)
}

async fn save_programme(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(p): Json<beta::Programme>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Err(why) = p.check() {
        return fail(StatusCode::BAD_REQUEST, why);
    }
    if let Some(server) = p.server_id.as_deref().filter(|s| !s.is_empty()) {
        match c.server_known(server).await {
            Ok(true) => {}
            Ok(false) => return fail(StatusCode::BAD_REQUEST, "No member server has that id."),
            Err(e) => return internal(e),
        }
    }
    match c.beta_save_programme(&p, &s.username, identity::now()).await {
        Ok(()) => {
            c.audit(
                &s.username,
                Some(&client),
                "beta: programme saved",
                &format!("{} ({}, {} places, server {})", p.id, p.state, p.capacity, p.server_id.as_deref().unwrap_or("none")),
            )
            .await;
            c.publish(Event::Beta);
            ok(json!({ "saved": p.id }))
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct RequestsQuery {
    #[serde(default)]
    state: Option<String>,
}

async fn requests(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>, Query(q): Query<RequestsQuery>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.beta_requests(&programme, q.state.as_deref().filter(|s| !s.is_empty())).await.map_or_else(internal, ok)
}

#[derive(Deserialize)]
struct Decision {
    approve: bool,
    #[serde(default)]
    reason: String,
}

async fn decide(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(id): Path<i64>, Json(d): Json<Decision>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !printable(&d.reason, 500, true) {
        return fail(StatusCode::BAD_REQUEST, "A reason of at most 500 characters.");
    }
    if !d.approve && d.reason.trim().is_empty() {
        return fail(StatusCode::BAD_REQUEST, "Say why it's declined: the player sees the reason.");
    }
    match c.beta_decide(id, d.approve, &d.reason, &s.username, identity::now()).await {
        Ok(Some((programme, name, state))) => {
            let what = if d.approve { "beta: request approved" } else { "beta: request declined" };
            c.audit(&s.username, Some(&client), what, &format!("{name} for {programme} ({state})")).await;
            c.publish(Event::Beta);
            ok(json!({ "state": state }))
        }
        Ok(None) => fail(StatusCode::NOT_FOUND, "No such request waiting for an answer."),
        Err(e) => internal(e),
    }
}

async fn members(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.beta_members(&programme).await.map_or_else(internal, ok)
}

#[derive(Deserialize)]
struct MemberChange {
    state: String,
    #[serde(default)]
    reason: String,
}

async fn set_member(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path((programme, identity)): Path<(String, String)>,
    Json(m): Json<MemberChange>,
) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !matches!(m.state.as_str(), "active" | "paused" | "removed") {
        return fail(StatusCode::BAD_REQUEST, "A member is made active, paused or removed.");
    }
    if !printable(&m.reason, 500, true) || (m.state != "active" && m.reason.trim().is_empty()) {
        return fail(StatusCode::BAD_REQUEST, "Say why (at most 500 characters): the player sees the reason.");
    }
    match c.beta_set_member(&programme, &identity, &m.state, &m.reason, identity::now()).await {
        Ok(true) => {
            c.audit(
                &s.username,
                Some(&client),
                &format!("beta: member {}", m.state),
                &format!("{} in {programme}: {}", identity::short(&identity), m.reason.trim()),
            )
            .await;
            c.publish(Event::Beta);
            ok(json!({ "state": m.state }))
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "No such member."),
        Err(e) => internal(e),
    }
}

/// A programme's playtests (BP12): the last 30 days' and those to come, with answers and summaries.
async fn playtests(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.beta_playtests_view(&programme, identity::now()).await.map_or_else(internal, ok)
}

async fn save_playtest(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path(programme): Path<String>,
    Json(e): Json<crate::beta_playtests::PlaytestEdit>,
) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let now = identity::now();
    let switches = match e.check(now) {
        Ok(sw) => sw,
        Err(why) => return fail(StatusCode::BAD_REQUEST, why),
    };
    match c.beta_playtest_save(&programme, &e, &switches, &s.username, now).await {
        Ok(Some(id)) => {
            c.audit(
                &s.username,
                Some(&client),
                "beta: playtest scheduled",
                &format!("{programme} #{id} at {}", crate::beta_playtests::nz_time(e.starts_at)),
            )
            .await;
            c.publish(Event::Beta);
            ok(json!({ "id": id }))
        }
        Ok(None) => fail(StatusCode::NOT_FOUND, "No such playtest (or it was called off)."),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct Cancel {
    reason: String,
}

async fn cancel_playtest(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path((programme, id)): Path<(String, i64)>,
    Json(x): Json<Cancel>,
) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if x.reason.trim().is_empty() || !printable(&x.reason, 300, false) {
        return fail(StatusCode::BAD_REQUEST, "Say why (at most 300 characters): the testers are told.");
    }
    match c.beta_playtest_cancel(&programme, id, &x.reason, identity::now()).await {
        Ok(true) => {
            c.audit(&s.username, Some(&client), "beta: playtest called off", &format!("{programme} #{id}: {}", x.reason.trim()))
                .await;
            c.publish(Event::Beta);
            ok(json!({ "cancelled": id }))
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "No such playtest, or it's already called off."),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct Discord {
    #[serde(default)]
    url: String,
}

/// Sets the programme's private Discord webhook (BP20; empty clears it). Wants a second factor
/// proved lately; the address isn't shown again.
async fn set_discord(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>, Json(d): Json<Discord>) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.beta_set_discord(&programme, &d.url).await {
        Ok(Ok(true)) => {
            let what = if d.url.trim().is_empty() {
                "beta: Discord webhook cleared"
            } else {
                "beta: Discord webhook set"
            };
            c.audit(&s.username, Some(&client), what, &programme).await;
            c.publish(Event::Beta);
            ok(json!({ "discord": !d.url.trim().is_empty() }))
        }
        Ok(Ok(false)) => fail(StatusCode::NOT_FOUND, "No such beta."),
        Ok(Err(why)) => fail(StatusCode::BAD_REQUEST, &why),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct CreditsQuery {
    /// Unix seconds: testers who played from then on (the release's first build's publishing).
    #[serde(default)]
    since: i64,
}

/// The testers to thank by name in a release's What's new (BP22): those who played from `since`
/// on and agreed to be named.
async fn credits(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(programme): Path<String>, Query(q): Query<CreditsQuery>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.beta_credits(&programme, q.since).await.map_or_else(internal, |names| ok(json!({ "names": names })))
}
