//! Sonos through the whole app: a stand-in for Sonos' cloud that keeps what
//! each room plays, and requests as the speakers send them. Signing in,
//! picking a room, playing, commands, edits, what is fetched and reported,
//! and above all what is left alone: other people's music, a queue that is
//! not the speaker's, and a room that was taken over.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::common::compat::CompatApp;
use crate::common::{Login, TestApp};

const KEY: &str = "sonos-key";
const SECRET: &str = "sonos-secret";
const TV: &str = "RINCON_TV:1";
const KITCHEN: &str = "RINCON_KITCHEN:1";

// --- the cloud ------------------------------------------------------------------

#[derive(Default)]
struct Cloud {
    /// What each room plays.
    playback: HashMap<String, Value>,
    /// The rooms, by id and speakers.
    groups: Vec<(String, String, Vec<String>)>,
    /// Which room a session holds.
    sessions: HashMap<String, String>,
    /// Queues handed over, by session.
    loads: Vec<(String, Value)>,
    /// Every command, `POST` and `path`, with its body.
    calls: Vec<(String, Value)>,
    /// Access tokens given out; only the last works.
    tokens: u32,
    /// Refuse to refresh.
    refuse: bool,
    /// Rooms asked what they play answer nothing useful, this many times.
    unclear: u32,
    /// Refuse to load a queue.
    full: bool,
}

type Shared = Arc<Mutex<Cloud>>;

async fn cloud(State(cloud): State<Shared>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    let method = request.method().to_string();
    let authorization = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
        .await
        .unwrap_or_else(|_| Bytes::new());
    let mut cloud = cloud.lock().unwrap();
    if path.ends_with("/oauth/access") {
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{KEY}:{SECRET}"));
        assert_eq!(authorization, format!("Basic {basic}"));
        if cloud.refuse {
            let refusal = Json(json!({ "error": "invalid_grant" }));
            return (StatusCode::BAD_REQUEST, refusal).into_response();
        }
        cloud.tokens += 1;
        return Json(json!({
            "access_token": format!("token-{}", cloud.tokens),
            "refresh_token": "refresh",
            "expires_in": 86_400,
        }))
        .into_response();
    }
    if authorization != format!("Bearer token-{}", cloud.tokens) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let path = path.trim_start_matches("/sonos-control/");
    let segments: Vec<String> = path
        .split('/')
        .map(|part| part.replace("%3A", ":"))
        .collect();
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    if method == "POST" {
        cloud.calls.push((segments.join("/"), body.clone()));
    }
    let known = |cloud: &Cloud, id: &str| cloud.groups.iter().any(|(group, _, _)| group == id);
    match (method.as_str(), segments.as_slice()) {
        ("GET", ["households"]) => Json(json!({ "households": [{ "id": "home" }] })),
        ("GET", ["households", _, "groups"]) => {
            let groups: Vec<Value> = cloud
                .groups
                .iter()
                .map(|(id, name, players)| {
                    json!({
                        "id": id, "name": name, "playerIds": players,
                        "playbackState": cloud.playback.get(id)
                            .map_or(json!("PLAYBACK_STATE_IDLE"), |p| p["playbackState"].clone()),
                    })
                })
                .collect();
            Json(json!({ "groups": groups }))
        }
        (_, ["groups", id, ..]) if !known(&cloud, id) => {
            let gone = Json(json!({ "errorCode": "ERROR_RESOURCE_GONE" }));
            return (StatusCode::GONE, gone).into_response();
        }
        ("GET", ["groups", _, "playback"]) if cloud.unclear > 0 => {
            cloud.unclear -= 1;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        ("POST", [.., "loadCloudQueue"]) if cloud.full => {
            return StatusCode::BAD_REQUEST.into_response();
        }
        ("GET", ["groups", id, "playback"]) => Json(
            cloud
                .playback
                .get(*id)
                .cloned()
                .unwrap_or_else(|| json!({ "playbackState": "PLAYBACK_STATE_IDLE" })),
        ),
        ("GET", ["groups", _, "groupVolume"]) => {
            Json(json!({ "volume": 15, "muted": false, "fixed": false }))
        }
        ("POST", ["groups", id, "playback", command @ ("play" | "pause")]) => {
            let state = if *command == "play" {
                "PLAYBACK_STATE_PLAYING"
            } else {
                "PLAYBACK_STATE_PAUSED"
            };
            if let Some(playback) = cloud.playback.get_mut(*id) {
                playback["playbackState"] = json!(state);
            }
            Json(json!({}))
        }
        ("POST", ["groups", id, "playbackSession"]) => {
            let session = format!("session-{}", cloud.sessions.len() + 1);
            cloud.sessions.insert(session.clone(), (*id).to_owned());
            Json(json!({ "sessionId": session }))
        }
        (
            "POST",
            [
                "playbackSessions",
                session,
                "playbackSession",
                "loadCloudQueue",
            ],
        ) => {
            let group = cloud.sessions[*session].clone();
            cloud.playback.insert(
                group,
                json!({
                    "playbackState": "PLAYBACK_STATE_PLAYING",
                    "queueVersion": body["queueVersion"],
                    "itemId": body["itemId"],
                    "positionMillis": body["positionMillis"],
                }),
            );
            cloud.loads.push(((*session).to_owned(), body));
            Json(json!({}))
        }
        ("POST", ["playbackSessions", session, "playbackSession", "skipToItem"]) => {
            let group = cloud.sessions[*session].clone();
            if let Some(playback) = cloud.playback.get_mut(&group) {
                playback["itemId"] = body["itemId"].clone();
                playback["positionMillis"] = body["positionMillis"].clone();
            }
            Json(json!({}))
        }
        ("POST", ["playbackSessions", session, "playbackSession", "seek"]) => {
            let group = cloud.sessions[*session].clone();
            if let Some(playback) = cloud.playback.get_mut(&group) {
                playback["positionMillis"] = body["positionMillis"].clone();
            }
            Json(json!({}))
        }
        _ => Json(json!({})),
    }
    .into_response()
}

// --- the rig --------------------------------------------------------------------

struct Rig {
    app: TestApp,
    cloud: Shared,
    user: Login,
    /// Track ids by title.
    tracks: HashMap<String, String>,
}

impl Rig {
    async fn start(tag: &str) -> Self {
        Self::start_with(tag, None).await
    }

    async fn start_with(tag: &str, ffmpeg: Option<std::path::PathBuf>) -> Self {
        let shared = Shared::default();
        shared.lock().unwrap().groups = vec![
            (TV.to_owned(), "TV".to_owned(), vec!["RINCON_TV".to_owned()]),
            (
                KITCHEN.to_owned(),
                "Kitchen".to_owned(),
                vec!["RINCON_KITCHEN".to_owned()],
            ),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback binds");
        let origin = format!("http://{}", listener.local_addr().expect("address"));
        let router = axum::Router::new()
            .fallback(cloud)
            .with_state(Arc::clone(&shared));
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let mut outbound = crate::common::closed_outbound();
        outbound.sonos_control = format!("{origin}/sonos-control");
        outbound.sonos_login = format!("{origin}/sonos-login");
        outbound.ffmpeg = ffmpeg;
        let app = CompatApp::start_with(tag, outbound).await.app;
        let user = app.login_user("sofa").await;
        let tracks = {
            let db = app.db();
            let mut rows = db
                .prepare("SELECT title, id FROM local_tracks")
                .expect("tracks read");
            let rows = rows
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("tracks read");
            rows.collect::<Result<_, _>>().expect("tracks read")
        };
        Self {
            app,
            cloud: shared,
            user,
            tracks,
        }
    }

    /// Everything an admin and the person do once.
    async fn linked(tag: &str) -> Self {
        let rig = Self::start(tag).await;
        rig.set_up().await;
        rig.link().await;
        rig
    }

    async fn set_up(&self) {
        let admin = self.app.login_admin().await;
        let admin = [("authorization", admin.as_str())];
        let settings = json!({
            "enabled": true, "client_id": KEY, "client_secret": SECRET,
            "speaker_address": "https://speakers.example.com",
        });
        let (status, saved) = self
            .app
            .call_through_busy("PUT", "/api/v3/settings/sonos", &admin, Some(settings))
            .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["client_secret"], "********");
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let user = [("authorization", self.user.authorization.as_str())];
        self.app
            .call(method, &format!("/api/v3{path}"), &user, body)
            .await
    }

    async fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, body) = self.call(method, path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {body}");
        body
    }

    async fn refused(&self, method: &str, path: &str, body: Option<Value>) -> String {
        let (status, body) = self.call(method, path, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {path}: {body}");
        body["error"]["code"].as_str().unwrap_or("").to_owned()
    }

    /// Start a sign-in; answers its state.
    async fn sign_in(&self) -> String {
        let page = self.ok("GET", "/sonos/auth", None).await;
        let page = reqwest::Url::parse(page["auth_url"].as_str().unwrap()).unwrap();
        let sent: HashMap<_, _> = page.query_pairs().into_owned().collect();
        assert_eq!(sent["client_id"], KEY);
        assert!(sent["redirect_uri"].ends_with("test.local/api/v3/sonos/callback"));
        sent["state"].clone()
    }

    async fn come_back(&self, query: &str) -> String {
        let uri = format!("/api/v3/sonos/callback?{query}");
        let (status, headers, _) = self.app.raw("GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        headers["location"].to_str().unwrap().to_owned()
    }

    async fn link(&self) {
        let state = self.sign_in().await;
        let to = self.come_back(&format!("code=good&state={state}")).await;
        assert_eq!(to, "/profile?sonos=connected");
    }

    fn ids(&self, titles: &[&str]) -> Vec<String> {
        titles
            .iter()
            .map(|title| self.tracks[*title].clone())
            .collect()
    }

    async fn play_in(&self, group: &str, titles: &[&str]) -> Value {
        let body = json!({
            "household_id": "home", "group_id": group, "track_ids": self.ids(titles),
        });
        let played = self.ok("POST", "/sonos/play", Some(body)).await;
        // The worker may have been as quick as the answer.
        assert_ne!(played["playback"]["state"], "ended", "{played}");
        // It sounds first, the room's volume is read right after.
        self.app
            .until("the room plays", || async {
                let playback = self.state("playing").await;
                playback["volume"].is_number().then_some(playback)
            })
            .await
    }

    /// Wait until the playback is in `state`.
    async fn state(&self, state: &str) -> Value {
        self.app
            .until(state, || async {
                let playback = self.ok("GET", "/sonos", None).await["playback"].clone();
                (playback["state"] == state).then_some(playback)
            })
            .await
    }

    async fn command(&self, body: Value) -> Value {
        self.ok("POST", "/sonos/command", Some(body)).await
    }

    /// The commands sent to rooms and sessions, without the subscriptions.
    fn sent(&self) -> Vec<String> {
        let cloud = self.cloud.lock().unwrap();
        let calls = cloud.calls.iter().map(|(path, _)| path.clone());
        calls
            .filter(|path| !path.ends_with("subscription"))
            .collect()
    }

    fn load(&self) -> Value {
        self.cloud
            .lock()
            .unwrap()
            .loads
            .last()
            .expect("a load")
            .1
            .clone()
    }

    /// One request as the speaker holding the last queue sends it.
    async fn speaker(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let load = self.load();
        let base = load["queueBaseUrl"].as_str().unwrap();
        let base = base.strip_prefix("https://speakers.example.com").unwrap();
        let mut all = vec![("authorization", load["httpAuthorization"].as_str().unwrap())];
        all.extend_from_slice(headers);
        self.app
            .raw(method, &format!("{base}{path}"), &all, body)
            .await
    }

    /// A song as a speaker gets it: told to wait, it asks again.
    async fn song(&self, path: &str, key: (&str, &str)) -> (HeaderMap, Vec<u8>) {
        self.app
            .until("the song is ready", || async {
                let (status, headers, song) = self.app.raw("GET", path, &[key], None).await;
                if status == StatusCode::SERVICE_UNAVAILABLE {
                    assert!(headers.contains_key("retry-after"));
                    return None;
                }
                assert_eq!(status, StatusCode::OK);
                Some((headers, song))
            })
            .await
    }

    async fn window(&self, query: &str) -> Value {
        let (status, headers, body) = self
            .speaker("GET", &format!("itemWindow?{query}"), &[], None)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store, no-transform");
        serde_json::from_slice(&body).unwrap()
    }

    async fn event(&self, seq: i64, kind: &str, target: (&str, &str), body: Value) -> StatusCode {
        let seq = seq.to_string();
        let mut hash = Sha256::new();
        for part in [&seq, "ns", kind, target.0, target.1, KEY, SECRET] {
            hash.update(part);
        }
        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash.finalize());
        let headers = [
            ("x-sonos-event-seq-id", seq.as_str()),
            ("x-sonos-namespace", "ns"),
            ("x-sonos-type", kind),
            ("x-sonos-target-type", target.0),
            ("x-sonos-target-value", target.1),
            ("x-sonos-event-signature", signature.as_str()),
        ];
        self.app
            .raw("POST", "/sonos/events", &headers, Some(body))
            .await
            .0
    }

    fn plays(&self) -> i64 {
        self.app
            .db()
            .query_row(
                "SELECT COUNT(*) FROM library_play_history WHERE user_id = ?1",
                [&self.user.user_id],
                |row| row.get(0),
            )
            .expect("history reads")
    }
}

const THREE: [&str; 3] = ["Airbag", "One", "Teardrop"];

// --- the journeys ----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_is_connected_once_and_with_its_own_sign_in() {
    let rig = Rig::start("sonos-link").await;
    let status = rig.ok("GET", "/sonos", None).await;
    assert_eq!(status["available"], false);
    rig.refused("GET", "/sonos/auth", None).await;

    rig.set_up().await;
    let status = rig.ok("GET", "/sonos", None).await;
    assert_eq!(
        (&status["available"], &status["login"]),
        (&json!(true), &json!("none"))
    );
    assert_eq!(
        rig.refused("GET", "/sonos/rooms", None).await,
        "SONOS_NOT_LINKED"
    );

    let state = rig.sign_in().await;
    assert_eq!(
        rig.come_back("code=good&state=guess").await,
        "/profile?sonos=error&reason=state"
    );
    assert_eq!(
        rig.come_back("error=access_denied").await,
        "/profile?sonos=error&reason=state"
    );
    let back = format!("code=good&state={state}");
    assert_eq!(rig.come_back(&back).await, "/profile?sonos=connected");
    assert_eq!(
        rig.come_back(&back).await,
        "/profile?sonos=error&reason=state"
    );
    assert_eq!(rig.ok("GET", "/sonos", None).await["login"], "linked");

    let rooms = rig.ok("GET", "/sonos/rooms", None).await;
    let tv = json!({
        "household_id": "home", "group_id": TV, "name": "TV", "playing": false,
    });
    assert_eq!(rooms[0], tv);

    // A new token is fetched when Sonos turns one down.
    rig.cloud.lock().unwrap().tokens += 1;
    rig.ok("GET", "/sonos/rooms", None).await;
    // And the person is told when it takes none any more.
    {
        let mut cloud = rig.cloud.lock().unwrap();
        cloud.tokens += 1;
        cloud.refuse = true;
    }
    assert_eq!(
        rig.refused("GET", "/sonos/rooms", None).await,
        "SONOS_LOGIN_EXPIRED"
    );
    assert_eq!(rig.ok("GET", "/sonos", None).await["login"], "expired");

    let (status, _) = rig.call("DELETE", "/me/connections/sonos", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(rig.ok("GET", "/sonos", None).await["login"], "none");
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_reads_the_key_and_the_addresses() {
    let rig = Rig::linked("sonos-admin").await;
    for path in ["/settings/sonos", "/settings/sonos/addresses"] {
        let (status, _) = rig.call("GET", path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    let admin = rig.app.login_admin().await;
    let (_, addresses) = rig
        .app
        .call(
            "GET",
            "/api/v3/settings/sonos/addresses",
            &[("authorization", admin.as_str())],
            None,
        )
        .await;
    assert_eq!(
        addresses,
        json!({
            "redirect": "http://test.local/api/v3/sonos/callback",
            "events": "https://speakers.example.com/sonos/events",
        })
    );
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_room_plays_the_queue_and_follows_the_remote() {
    let rig = Rig::linked("sonos-play").await;
    let playing = rig.play_in(TV, &THREE).await;
    assert_eq!(playing["room"], "TV");
    assert_eq!(playing["track"]["title"], "Airbag");
    assert_eq!(
        (&playing["index"], &playing["count"]),
        (&json!(0), &json!(3))
    );
    assert_eq!(playing["volume"], 15);

    // The speaker is handed the address and the key, and no song's name.
    let load = rig.load();
    assert_eq!(load["useHttpAuthorizationForMedia"], true);
    assert_eq!(load["itemId"], "1");
    assert!(load.get("trackMetadata").is_none());

    // Next goes to our session, never to whoever holds the room.
    let next = rig.command(json!({ "action": "next" })).await;
    assert_eq!(
        (&next["index"], &next["track"]["title"]),
        (&json!(1), &json!("One"))
    );
    let jumped = rig.command(json!({ "action": "jump", "item_id": 3 })).await;
    assert_eq!(jumped["track"]["title"], "Teardrop");
    assert_eq!(
        rig.refused("POST", "/sonos/command", Some(json!({ "action": "next" })))
            .await,
        "SONOS_LAST_SONG"
    );
    let paused = rig.command(json!({ "action": "pause" })).await;
    assert_eq!(paused["state"], "paused");
    let louder = rig
        .command(json!({ "action": "volume_by", "delta": 2 }))
        .await;
    assert_eq!(louder["volume"], 17);
    assert!(louder["rev"].as_i64() > paused["rev"].as_i64());
    assert_eq!(
        rig.sent(),
        [
            "groups/RINCON_TV:1/playbackSession",
            "playbackSessions/session-1/playbackSession/loadCloudQueue",
            "playbackSessions/session-1/playbackSession/skipToItem",
            "playbackSessions/session-1/playbackSession/skipToItem",
            "groups/RINCON_TV:1/playback/pause",
            "groups/RINCON_TV:1/groupVolume/relative",
        ]
    );

    // Stopping says where it stood.
    let stood = rig.ok("DELETE", "/sonos/play", None).await;
    assert_eq!(
        (&stood["state"], &stood["ended_by"]),
        (&json!("ended"), &json!("stopped"))
    );
    assert_eq!(stood["track"]["title"], "Teardrop");
    assert_eq!(
        rig.refused("DELETE", "/sonos/play", None).await,
        "SONOS_NOTHING_PLAYING"
    );
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speakers_fetch_the_queue_and_the_songs_and_nobody_else_does() {
    let rig = Rig::linked("sonos-speaker").await;
    rig.play_in(TV, &THREE).await;

    let window = rig
        .window("itemId=&previousWindowSize=9&upcomingWindowSize=1")
        .await;
    assert_eq!(window["includesBeginningOfQueue"], true);
    assert_eq!(window["includesEndOfQueue"], false);
    assert_eq!(window["items"].as_array().unwrap().len(), 2);
    let first = &window["items"][0];
    assert_eq!(
        (&first["id"], &first["deleted"]),
        (&json!("1"), &json!(false))
    );
    assert_eq!(first["track"]["contentType"], "audio/flac");
    assert_eq!(first["track"]["name"], "Airbag");
    let load = rig.load();
    assert_eq!(window["queueVersion"], load["queueVersion"]);
    let (_, _, version) = rig.speaker("GET", "version", &[], None).await;
    let version: Value = serde_json::from_slice(&version).unwrap();
    assert_eq!(version["queueVersion"], load["queueVersion"]);
    let (_, _, context) = rig.speaker("GET", "context", &[], None).await;
    let context: Value = serde_json::from_slice(&context).unwrap();
    assert_eq!(context["playbackPolicies"]["canSkip"], true);
    assert_eq!(context["queueVersion"], load["queueVersion"]);

    // The song: whole, by range, and its size alone.
    let media = first["track"]["mediaUrl"].as_str().unwrap();
    let media = media.strip_prefix("https://speakers.example.com").unwrap();
    let key = ("authorization", load["httpAuthorization"].as_str().unwrap());
    let (status, headers, whole) = rig.app.raw("GET", media, &[key], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "audio/flac");
    assert_eq!(headers["cache-control"], "no-store, no-transform");
    let range = [key, ("range", "bytes=10-19")];
    let (status, _, part) = rig.app.raw("GET", media, &range, None).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part, whole[10..20]);
    let (status, headers, none) = rig.app.raw("HEAD", media, &[key], None).await;
    assert_eq!((status, none.len()), (StatusCode::OK, 0));
    assert_eq!(headers["content-length"], whole.len().to_string().as_str());

    // The cover needs its own signature and nothing else.
    let cover = first["track"]["imageUrl"].as_str().unwrap();
    let cover = cover.strip_prefix("https://speakers.example.com").unwrap();
    let (bare, _) = cover.split_once('?').unwrap();
    let other = cover.replace("/cover/1?", "/cover/2?");

    let q = media.split_once("/media/").unwrap().0;
    let wrong = [("authorization", "Bearer 00")];
    for (method, uri, headers) in [
        ("GET", format!("{q}/v2.3/itemWindow"), &wrong[..]),
        ("GET", format!("{q}/v2.3/version"), &[]),
        ("GET", format!("{q}/v2.3/context"), &wrong),
        ("POST", format!("{q}/v2.3/timePlayed"), &wrong),
        ("GET", media.to_owned(), &wrong),
        ("GET", media.to_owned(), &[]),
        ("HEAD", media.to_owned(), &[]),
        ("GET", bare.to_owned(), &[]),
        ("GET", other, &[]),
        ("GET", "/sonos/q/other/v2.3/version".to_owned(), &[key]),
        // Neither a wrong method nor an unknown address shows the web page.
        ("DELETE", media.to_owned(), &[key]),
        ("GET", "/sonos/anything".to_owned(), &[]),
        ("GET", "/sonos/events".to_owned(), &[]),
    ] {
        let (status, _, body) = rig.app.raw(method, &uri, headers, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("<html"), "{method} {uri}: {text}");
    }
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_play_counts_once_however_often_it_is_reported() {
    let rig = Rig::linked("sonos-count").await;
    rig.play_in(TV, &THREE).await;
    let before = rig.plays();
    let report = |kind: &str, id: &str, item: &str, played: i64| {
        json!({ "items": [{
            "reportId": id, "id": item, "type": kind, "positionMillis": played,
            "durationPlayedMillis": played, "timeSincePlaybackMillis": 0,
        }]})
    };
    for body in [
        report("update", "a", "1", 0),
        report("update", "a", "1", 600_000),
        report("update", "a", "1", 600_001),
        report("final", "a", "1", 600_002),
    ] {
        let (status, _, _) = rig.speaker("POST", "timePlayed", &[], Some(body)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    rig.app
        .until("the play is in history", || async {
            (rig.plays() == before + 1).then_some(())
        })
        .await;
    // A report alone, with no event, moves the remote on.
    let (status, _, _) = rig
        .speaker(
            "POST",
            "timePlayed",
            &[],
            Some(report("update", "b", "2", 100)),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let playback = rig.ok("GET", "/sonos", None).await["playback"].clone();
    assert_eq!(playback["track"]["title"], "One");
    assert_eq!(rig.plays(), before + 1);
    // A report that comes late, or makes no sense, is taken all the same.
    rig.ok("DELETE", "/sonos/play", None).await;
    for body in [report("final", "b", "2", 100), json!({ "items": 7 })] {
        let (status, _, _) = rig.speaker("POST", "timePlayed", &[], Some(body)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_peoples_music_is_left_alone() {
    let rig = Rig::linked("sonos-foreign").await;
    rig.play_in(TV, &THREE).await;
    let foreign = json!({
        "playbackState": "PLAYBACK_STATE_PLAYING", "queueVersion": "theirs", "itemId": "x",
    });
    rig.cloud
        .lock()
        .unwrap()
        .playback
        .insert(TV.to_owned(), foreign);
    let calls = rig.sent().len();
    assert_eq!(
        rig.refused("POST", "/sonos/command", Some(json!({ "action": "pause" })))
            .await,
        "SONOS_TAKEN_OVER"
    );
    let playback = rig.ok("GET", "/sonos", None).await["playback"].clone();
    assert_eq!(
        (&playback["state"], &playback["ended_by"]),
        (&json!("ended"), &json!("taken_over"))
    );
    // Nor is it paused by a play in another room, or by disconnecting.
    rig.play_in(KITCHEN, &THREE).await;
    rig.call("DELETE", "/me/connections/sonos", None).await;
    let sent = rig.sent();
    assert!(
        sent[calls..].iter().all(|path| !path.contains("RINCON_TV")),
        "{sent:?}"
    );
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_room_takes_over_from_the_one_before() {
    let rig = Rig::linked("sonos-move").await;
    let first = rig.play_in(TV, &THREE).await;
    let second = rig.play_in(KITCHEN, &["One"]).await;
    assert_ne!(first["queue_id"], second["queue_id"]);
    assert_eq!(second["room"], "Kitchen");
    {
        let cloud = rig.cloud.lock().unwrap();
        assert_eq!(cloud.playback[TV]["playbackState"], "PLAYBACK_STATE_PAUSED");
    }
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_are_believed_only_signed_and_in_order() {
    let rig = Rig::linked("sonos-events").await;
    let playing = rig.play_in(TV, &THREE).await;
    let version = rig.load()["queueVersion"].clone();
    let status = |state: &str, item: &str, version: &Value| {
        json!({
            "playbackState": format!("PLAYBACK_STATE_{state}"), "itemId": item,
            "positionMillis": 100, "queueVersion": version,
        })
    };
    let now = playing["now_ms"].as_i64().unwrap();
    let tv = ("groupId", TV);

    let unsigned = [("x-sonos-type", "playbackStatus")];
    let (answer, _, _) = rig
        .app
        .raw("POST", "/sonos/events", &unsigned, Some(json!({})))
        .await;
    assert_eq!(answer, StatusCode::NOT_FOUND);

    let paused = status("PAUSED", "2", &version);
    assert_eq!(
        rig.event(now + 10, "playbackStatus", tv, paused).await,
        StatusCode::OK
    );
    let playback = rig.state("paused").await;
    assert_eq!(
        (&playback["index"], &playback["position_ms"]),
        (&json!(1), &json!(100))
    );
    // One sent before it and delivered after it changes nothing.
    let old = status("PLAYING", "1", &version);
    assert_eq!(
        rig.event(now + 5, "playbackStatus", tv, old).await,
        StatusCode::OK
    );
    assert_eq!(rig.ok("GET", "/sonos", None).await["playback"]["index"], 1);
    // Another room is another matter.
    let volume = json!({ "volume": 40, "muted": false, "fixed": false });
    rig.event(
        now + 20,
        "groupVolume",
        ("groupId", KITCHEN),
        volume.clone(),
    )
    .await;
    assert_eq!(
        rig.ok("GET", "/sonos", None).await["playback"]["volume"],
        15
    );
    rig.event(now + 20, "groupVolume", tv, volume).await;
    assert_eq!(
        rig.ok("GET", "/sonos", None).await["playback"]["volume"],
        40
    );

    // Word of someone else's music that the room does not bear out.
    let theirs = status("PLAYING", "x", &json!("theirs"));
    rig.event(now + 30, "playbackStatus", tv, theirs).await;
    rig.state("playing").await;

    let lost = json!({ "errorCode": "ERROR_SESSION_EVICTED" });
    let session = ("playbackSessionId", "session-1");
    rig.event(now + 40, "sessionError", session, lost).await;
    assert_eq!(rig.state("ended").await["ended_by"], "taken_over");
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_room_grouped_anew_is_found_again() {
    let rig = Rig::linked("sonos-regroup").await;
    let playing = rig.play_in(TV, &THREE).await;
    let both = "RINCON_KITCHEN:2";
    {
        let mut cloud = rig.cloud.lock().unwrap();
        let playback = cloud.playback.remove(TV).unwrap();
        cloud.playback.insert(both.to_owned(), playback);
        cloud.groups = vec![(
            both.to_owned(),
            "Kitchen + 1".to_owned(),
            vec!["RINCON_KITCHEN".to_owned(), "RINCON_TV".to_owned()],
        )];
    }
    let now = playing["now_ms"].as_i64().unwrap();
    let gone = json!({ "groupStatus": "GROUP_STATUS_GONE" });
    rig.event(now, "groupCoordinatorChanged", ("groupId", TV), gone)
        .await;
    rig.app
        .until("the room is found", || async {
            let playback = rig.ok("GET", "/sonos", None).await["playback"].clone();
            (playback["group_id"] == both).then_some(())
        })
        .await;
    let paused = rig.command(json!({ "action": "pause" })).await;
    assert_eq!(
        (&paused["room"], &paused["state"]),
        (&json!("Kitchen + 1"), &json!("paused"))
    );

    // Gone for good ends it.
    rig.cloud.lock().unwrap().groups.clear();
    let gone = json!({ "groupStatus": "GROUP_STATUS_GONE" });
    rig.event(now + 1, "groupCoordinatorChanged", ("groupId", both), gone)
        .await;
    assert_eq!(rig.state("ended").await["ended_by"], "room_gone");
    rig.app.stop().await;
}

/// The kitchen, now with the living room, plays something else.
fn grouped_with_a_radio(rig: &Rig) {
    let radio = json!({
        "playbackState": "PLAYBACK_STATE_PLAYING", "queueVersion": "radio", "itemId": "x",
    });
    let mut cloud = rig.cloud.lock().unwrap();
    cloud.playback.clear();
    cloud.playback.insert("RINCON_SOFA:1".to_owned(), radio);
    cloud.groups = vec![(
        "RINCON_SOFA:1".to_owned(),
        "Sofa + 1".to_owned(),
        vec!["RINCON_SOFA".to_owned(), "RINCON_TV".to_owned()],
    )];
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_room_grouped_with_other_music_is_not_taken_over_by_play() {
    let rig = Rig::linked("sonos-regroup-foreign").await;
    rig.play_in(TV, &THREE).await;
    rig.command(json!({ "action": "pause" })).await;
    grouped_with_a_radio(&rig);
    let calls = rig.sent().len();
    assert_eq!(
        rig.refused("POST", "/sonos/command", Some(json!({ "action": "play" })))
            .await,
        "SONOS_ROOM_GONE"
    );
    assert_eq!(rig.state("ended").await["ended_by"], "room_gone");
    assert_eq!(rig.sent().len(), calls, "{:?}", rig.sent());
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queue_ends_once_its_speakers_joined_a_silent_room() {
    let rig = Rig::linked("sonos-regroup-silent").await;
    let playing = rig.play_in(TV, &THREE).await;
    grouped_with_a_radio(&rig);
    rig.cloud.lock().unwrap().playback.clear();
    let now = playing["now_ms"].as_i64().unwrap();
    let gone = json!({ "groupStatus": "GROUP_STATUS_GONE" });
    rig.event(now, "groupCoordinatorChanged", ("groupId", TV), gone)
        .await;
    assert_eq!(rig.state("ended").await["ended_by"], "room_gone");
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queue_outlives_a_room_that_is_unclear_for_a_moment() {
    let rig = Rig::linked("sonos-unclear").await;
    let playing = rig.play_in(TV, &THREE).await;
    let both = "RINCON_TV:2";
    {
        let mut cloud = rig.cloud.lock().unwrap();
        let playback = cloud.playback.remove(TV).unwrap();
        cloud.playback.insert(both.to_owned(), playback);
        cloud.groups[0].0 = both.to_owned();
        // Tries of one question included.
        cloud.unclear = 1;
    }
    let now = playing["now_ms"].as_i64().unwrap();
    let gone = json!({ "groupStatus": "GROUP_STATUS_GONE" });
    rig.event(now, "groupCoordinatorChanged", ("groupId", TV), gone)
        .await;
    rig.app
        .until("the room is found", || async {
            let playback = rig.ok("GET", "/sonos", None).await["playback"].clone();
            assert_ne!(playback["state"], "ended");
            (playback["group_id"] == both).then_some(())
        })
        .await;
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_speaker_that_lost_the_queue_is_handed_it_again() {
    let rig = Rig::linked("sonos-again").await;
    rig.play_in(TV, &THREE).await;
    rig.command(json!({ "action": "next" })).await;
    rig.command(json!({ "action": "pause" })).await;
    // A power cut: it knows of no queue any more.
    rig.cloud.lock().unwrap().playback.clear();
    let started = rig.command(json!({ "action": "play" })).await;
    assert_eq!(started["state"], "starting");
    let playing = rig.state("playing").await;
    assert_eq!(playing["track"]["title"], "One");
    assert_eq!(rig.load()["itemId"], "2");

    // One that takes nothing ends the queue, which never stays starting.
    {
        let mut cloud = rig.cloud.lock().unwrap();
        cloud.playback.clear();
        cloud.full = true;
    }
    rig.command(json!({ "action": "play" })).await;
    assert_eq!(rig.state("ended").await["ended_by"], "unreachable");
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_songs_to_come_can_be_changed() {
    let rig = Rig::linked("sonos-edit").await;
    let playing = rig.play_in(TV, &THREE).await;
    let id = playing["queue_id"].clone();
    let titles = |queue: &Value| -> Vec<String> {
        let tracks = queue["tracks"].as_array().unwrap();
        let title = |id: &Value| {
            let track = tracks.iter().find(|track| &track["id"] == id).unwrap();
            track["title"].as_str().unwrap().to_owned()
        };
        let items = queue["items"].as_array().unwrap();
        items.iter().map(|item| title(&item["track_id"])).collect()
    };
    let add = json!({
        "queue_id": id, "track_ids": rig.ids(&["Song A"]), "next": true,
    });
    let added = rig
        .ok("POST", "/sonos/queue/tracks", Some(add.clone()))
        .await;
    assert_eq!(added["playback"]["count"], 4);
    let queue = rig.ok("GET", "/sonos/queue", None).await;
    assert_eq!(titles(&queue), ["Airbag", "Song A", "One", "Teardrop"]);
    assert!(queue["queue_version"].as_i64() > playing["queue_version"].as_i64());

    let upcoming = json!({
        "queue_id": id, "after_item_id": 1, "track_ids": rig.ids(&["Teardrop", "Teardrop"]),
    });
    rig.ok("PUT", "/sonos/queue/upcoming", Some(upcoming.clone()))
        .await;
    let queue = rig.ok("GET", "/sonos/queue", None).await;
    assert_eq!(titles(&queue), ["Airbag", "Teardrop", "Teardrop"]);
    // The speaker learns what is gone from the same list.
    let window = rig.window("itemId=1").await;
    let gone: Vec<bool> = window["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["deleted"].as_bool().unwrap())
        .collect();
    assert_eq!(gone.iter().filter(|gone| !**gone).count(), 3);
    assert_eq!(gone.iter().filter(|gone| **gone).count(), 3);
    rig.app
        .until("the speaker is told", || async {
            rig.sent()
                .iter()
                .any(|path| path.ends_with("refreshCloudQueue"))
                .then_some(())
        })
        .await;

    // Once the room has moved on, or plays another queue, nothing changes.
    rig.command(json!({ "action": "next" })).await;
    assert_eq!(
        rig.refused("PUT", "/sonos/queue/upcoming", Some(upcoming))
            .await,
        "CONFLICT"
    );
    let other = json!({ "queue_id": "other", "track_ids": rig.ids(&["One"]) });
    assert_eq!(
        rig.refused("POST", "/sonos/queue/tracks", Some(other))
            .await,
        "CONFLICT"
    );
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_loses_neither_the_queue_nor_the_login() {
    let mut rig = Rig::linked("sonos-restart").await;
    rig.play_in(TV, &THREE).await;
    rig.command(json!({ "action": "next" })).await;
    rig.app = rig.app.restart().await;
    // The speaker carries on at once, and is what says where it is, which
    // the server had not written down.
    let window = rig.window("itemId=2").await;
    assert_eq!(window["items"].as_array().unwrap().len(), 3);
    let far = json!({ "items": [{
        "reportId": "r", "id": "2", "type": "update", "positionMillis": 60_000,
        "durationPlayedMillis": 60_000, "timeSincePlaybackMillis": 0,
    }]});
    rig.speaker("POST", "timePlayed", &[], Some(far)).await;
    let next = rig.command(json!({ "action": "next" })).await;
    assert_eq!(next["track"]["title"], "Teardrop");
    let skip = {
        // Subscribing anew after the restart goes on beside it.
        let cloud = rig.cloud.lock().unwrap();
        let mut calls = cloud.calls.iter().rev();
        let skip = calls.find(|(path, _)| path.ends_with("skipToItem"));
        skip.expect("a skip").1.clone()
    };
    assert_eq!(
        (&skip["itemId"], &skip["playOnCompletion"]),
        (&json!("3"), &json!(true))
    );
    rig.app
        .until("the room is asked", || async {
            let playback = rig.ok("GET", "/sonos", None).await["playback"].clone();
            (playback["state"] == "playing" && playback["index"] == 2).then_some(())
        })
        .await;
    // What is kept is sealed, and no link of the person's.
    let kept: String = rig
        .app
        .db()
        .query_row(
            "SELECT connection_data FROM user_connections WHERE service = 'sonos_queue'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!kept.contains("RINCON"), "{kept}");
    let links = rig.ok("GET", "/me/connections", None).await.to_string();
    assert!(!links.contains("sonos_queue"), "{links}");
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn songs_the_speakers_do_not_take_are_named_and_left_out() {
    let rig = Rig::linked("sonos-left-out").await;
    rig.app
        .seed("UPDATE local_tracks SET sample_rate = 96000 WHERE title = 'One'")
        .await;
    let one = rig.ids(&["One"]);
    let body = json!({
        "household_id": "home", "group_id": TV, "start": 1,
        "track_ids": rig.ids(&THREE), "position_ms": 5000,
    });
    let played = rig.ok("POST", "/sonos/play", Some(body)).await;
    assert_eq!(played["left_out"], json!(one));
    assert_eq!(played["playback"]["count"], 2);
    // The next song starts at its beginning.
    assert_eq!(played["playback"]["track"]["title"], "Teardrop");
    assert_eq!(played["playback"]["position_ms"], 0);
    let body = json!({ "household_id": "home", "group_id": TV, "track_ids": one });
    assert_eq!(
        rig.refused("POST", "/sonos/play", Some(body)).await,
        "SONOS_NOTHING_PLAYABLE"
    );
    let body =
        json!({ "household_id": "home", "group_id": "gone", "track_ids": rig.ids(&["Airbag"]) });
    assert_eq!(
        rig.refused("POST", "/sonos/play", Some(body)).await,
        "SONOS_ROOM_GONE"
    );
    rig.app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_plays_what_their_library_lets_them() {
    let rig = Rig::linked("sonos-restricted").await;
    rig.play_in(TV, &THREE).await;
    let window = rig.window("itemId=1").await;
    let media = window["items"][0]["track"]["mediaUrl"].as_str().unwrap();
    let media = media.strip_prefix("https://speakers.example.com").unwrap();
    let load = rig.load();
    let key = ("authorization", load["httpAuthorization"].as_str().unwrap());
    assert_eq!(
        rig.app.raw("GET", media, &[key], None).await.0,
        StatusCode::OK
    );
    // Their adds wait for an admin from now on, and nothing is in it yet.
    let own = "UPDATE auth_users SET library_mode = 'own', adds_need_approval = 1 WHERE id = ?1";
    rig.app.seed_with(own, [rig.user.user_id.clone()]).await;
    assert_eq!(
        rig.app.raw("GET", media, &[key], None).await.0,
        StatusCode::NOT_FOUND
    );
    let body = json!({
        "household_id": "home", "group_id": TV, "track_ids": rig.ids(&THREE),
    });
    assert_eq!(
        rig.refused("POST", "/sonos/play", Some(body)).await,
        "SONOS_NOTHING_PLAYABLE"
    );
    rig.app.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_song_beyond_48_khz_is_converted_before_the_speaker_asks() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = crate::common::ScratchDir::new("sonos-ffmpeg");
    let ffmpeg = dir.join("ffmpeg");
    // Its output is its input, after a mark.
    let script = "#!/bin/sh\nfor out; do :; done\n{ printf converted; cat; } > \"$out\"\n";
    std::fs::write(&ffmpeg, script).unwrap();
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
    let rig = Rig::start_with("sonos-convert", Some(ffmpeg)).await;
    rig.set_up().await;
    rig.link().await;
    rig.app
        .seed("UPDATE local_tracks SET sample_rate = 96000 WHERE title IN ('One', 'Song A')")
        .await;
    rig.play_in(TV, &["One", "Airbag", "Song A"]).await;
    let window = rig.window("itemId=1").await;
    let track = &window["items"][0]["track"];
    assert_eq!(track["contentType"], "audio/flac");
    let media = track["mediaUrl"].as_str().unwrap();
    let media = media.strip_prefix("https://speakers.example.com").unwrap();
    let load = rig.load();
    let key = ("authorization", load["httpAuthorization"].as_str().unwrap());
    let (headers, song) = rig.song(media, key).await;
    assert_eq!(headers["content-type"], "audio/flac");
    assert!(song.starts_with(b"converted"));
    let range = [key, ("range", "bytes=0-8")];
    let (status, _, part) = rig.app.raw("GET", media, &range, None).await;
    assert_eq!(
        (status, part.as_slice()),
        (StatusCode::PARTIAL_CONTENT, &b"converted"[..])
    );
    // The songs after it are made ready as well, and a skip there arrives.
    let third = media.replace("/media/1", "/media/3");
    rig.song(&third, key).await;
    rig.command(json!({ "action": "jump", "item_id": 3 })).await;
    rig.app
        .until("the room goes there", || async {
            let playback = rig.ok("GET", "/sonos", None).await["playback"].clone();
            (playback["track"]["title"] == "Song A").then_some(())
        })
        .await;
    rig.app.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_played_before_is_silenced_though_the_next_never_sounded() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = crate::common::ScratchDir::new("sonos-hold");
    let (ffmpeg, hold) = (dir.join("ffmpeg"), dir.join("hold"));
    // Converts nothing while `hold` is there.
    let script = format!(
        "#!/bin/sh\nwhile [ -e '{}' ]; do sleep 0.05; done\nfor out; do :; done\ncat > \"$out\"\n",
        hold.display()
    );
    std::fs::write(&ffmpeg, script).unwrap();
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(&hold, "").unwrap();
    let rig = Rig::start_with("sonos-hold", Some(ffmpeg)).await;
    rig.set_up().await;
    rig.link().await;
    rig.app
        .seed("UPDATE local_tracks SET sample_rate = 96000 WHERE title = 'One'")
        .await;
    let next = json!({
        "household_id": "home", "group_id": KITCHEN, "track_ids": rig.ids(&["One"]),
    });
    let kitchen = || {
        let cloud = rig.cloud.lock().unwrap();
        cloud.playback[KITCHEN]["playbackState"].clone()
    };

    rig.play_in(KITCHEN, &["Airbag"]).await;
    rig.ok("POST", "/sonos/play", Some(next.clone())).await;
    assert_eq!(kitchen(), "PLAYBACK_STATE_PLAYING");
    let stopped = rig.ok("DELETE", "/sonos/play", None).await;
    assert_eq!(stopped["ended_by"], "stopped");
    assert_eq!(kitchen(), "PLAYBACK_STATE_PAUSED");

    rig.play_in(KITCHEN, &["Airbag"]).await;
    rig.ok("POST", "/sonos/play", Some(next)).await;
    rig.play_in(TV, &["Airbag"]).await;
    assert_eq!(kitchen(), "PLAYBACK_STATE_PAUSED");
    std::fs::remove_file(&hold).unwrap();
    rig.app.stop().await;
}
