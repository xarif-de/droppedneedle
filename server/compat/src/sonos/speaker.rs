//! What the speakers ask this server: the queue (Sonos' cloud queue
//! protocol, version 2.3), the songs, their covers, and what they report
//! back.
//!
//! No session and no database read comes before the caller is known: every
//! address names a queue, and its token is worked out from the queue's id
//! and the data key, so checking it costs one hash. The speakers send it as
//! a header with every request, for the songs too, so no address holds it.
//! Covers are asked for by people's phones without that header and are
//! signed one by one instead.
//!
//! **Answers matter here.** A 404 makes a speaker drop its queue and a 500
//! is final, but a 503 with `Retry-After` is tried again. So a wrong token
//! and an unknown queue are 404, and everything that may pass is 503. For a
//! song, though, a speaker takes any refusal as final: it goes on to the next
//! at once and stops after ten. It waits about nine seconds for the first
//! bytes, so a song being converted is waited for here. A report is always
//! taken: the last one of a queue comes after the queue is gone.

use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};

use droppedneedle_catalog::local::player::PlayerTrack;
use droppedneedle_kernel::events::SonosEnd;
use droppedneedle_kernel::extract::ValidQuery;
use droppedneedle_kernel::mount::CompatRoutes;
use droppedneedle_kernel::runtime_config::Crypto;
use droppedneedle_media::playback::rules::meets_subsonic_threshold;
use droppedneedle_media::stream::engine::{StreamMedia, StreamParams};
use droppedneedle_media::stream::framing::{FramedBody, StreamConditions, frame};
use droppedneedle_media::stream::whole::{Target, WholeError};

use super::queue::Item;
use super::{Sonos, SonosError, Work};
use crate::body::AudioBody;
use crate::subsonic::share::{sig_of, sign_mac, verify_mac};

const QUEUE_PURPOSE: &str = "sonos-queue";
const COVER_PURPOSE: &str = "sonos-cover";
/// Largest report or event read.
pub(super) const MAX_BODY_BYTES: usize = 64 * 1024;
/// Seconds a speaker waits before it asks again.
const RETRY_AFTER: &str = "2";
/// Songs a window holds on each side when the speaker names no size.
const WINDOW: usize = 10;
/// How long a request waits for a conversion under way.
const CONVERSION_TRIES: u32 = 20;
const CONVERSION_PAUSE: std::time::Duration = std::time::Duration::from_millis(400);
/// A report this close to a song's start says the speaker is there now.
const JUST_STARTED_MS: i64 = 15 * 1000;
/// How far a song's position may be off before the remotes are told.
const DRIFT_MS: i64 = 3 * 1000;
/// Between two questions to a room whose reports do not fit.
const DOUBT_MS: i64 = 5 * 1000;

/// The `Authorization` value the speakers of queue `id` send.
pub(super) fn authorization(crypto: &Crypto, id: &str) -> String {
    format!(
        "Bearer {}",
        sign_mac(crypto, QUEUE_PURPOSE, id.as_bytes(), 32)
    )
}

fn authorized(crypto: &Crypto, id: &str, headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| verify_mac(crypto, QUEUE_PURPOSE, id.as_bytes(), 32, token))
}

/// Whether the speakers take the file as it is: MP3, FLAC and M4A, up to
/// 48 kHz, 24 bit and stereo. Checked against real ones on 2026-12-28;
/// they skip a song over 48 kHz.
pub(super) fn plays_as_is(track: &PlayerTrack) -> bool {
    content_type(track).is_some()
        && track.sample_rate.is_none_or(|rate| rate <= 48_000)
        && track.channels.is_none_or(|channels| channels <= 2)
        && track.bit_depth.is_none_or(|depth| depth <= 24)
}

fn content_type(track: &PlayerTrack) -> Option<&'static str> {
    match track.format.as_str() {
        "mp3" => Some("audio/mpeg"),
        "flac" => Some("audio/flac"),
        "m4a" | "mp4" | "alac" => Some("audio/mp4"),
        _ => None,
    }
}

/// Everything under `/sonos/`, without a session. A wrong method is a 404
/// like any other address that is not here.
pub(crate) fn routes(sonos: Sonos) -> CompatRoutes {
    CompatRoutes::new()
        .at("/sonos/q/{queue}/v2.3/context", get(context))
        .at("/sonos/q/{queue}/v2.3/itemWindow", get(item_window))
        .at("/sonos/q/{queue}/v2.3/version", get(version))
        .at("/sonos/q/{queue}/v2.3/timePlayed", post(time_played))
        .at("/sonos/q/{queue}/media/{item}", get(media))
        .at("/sonos/q/{queue}/cover/{item}", get(cover))
        .at("/sonos/events", post(super::events::receive))
        .method_not_allowed_fallback(|| async { StatusCode::NOT_FOUND })
        .with_state(sonos)
}

/// Why a speaker gets no answer.
#[derive(Debug)]
enum Refusal {
    /// Not here, or not for the caller.
    NotFound,
    /// Not now.
    Later,
}

impl Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound => StatusCode::NOT_FOUND.into_response(),
            Self::Later => later(),
        }
    }
}

fn later() -> Response {
    let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static(RETRY_AFTER));
    response
}

fn answer(result: Result<Response, Refusal>) -> Response {
    let mut response = result.unwrap_or_else(Refusal::into_response);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    response
}

impl From<SonosError> for Refusal {
    fn from(error: SonosError) -> Self {
        tracing::warn!(?error, "a sonos speaker is asked to try again");
        Self::Later
    }
}

// --- the queue ----------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Versions {
    context_version: &'static str,
    queue_version: String,
}

/// The context never changes: what a queue is made from is not told.
const CONTEXT_VERSION: &str = "1";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Context {
    #[serde(flatten)]
    versions: Versions,
    container: Container,
    reports: Reports,
    playback_policies: Policies,
}

#[derive(Serialize)]
struct Container {
    r#type: &'static str,
    name: &'static str,
    service: Named,
}

#[derive(Serialize)]
struct Named {
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Reports {
    send_update_after_millis: i64,
    periodic_interval_millis: i64,
    send_playback_actions: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Policies {
    can_skip: bool,
    limited_skips: bool,
    can_skip_to_item: bool,
    can_skip_back: bool,
    can_seek: bool,
    can_repeat: bool,
    can_repeat_one: bool,
    can_crossfade: bool,
    can_shuffle: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ItemWindow {
    includes_beginning_of_queue: bool,
    includes_end_of_queue: bool,
    #[serde(flatten)]
    versions: Versions,
    items: Vec<WindowItem>,
}

#[derive(Serialize)]
struct WindowItem {
    id: String,
    deleted: bool,
    track: Track,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Track {
    r#type: &'static str,
    name: String,
    content_type: &'static str,
    media_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artist: Option<Named>,
    #[serde(skip_serializing_if = "Option::is_none")]
    album: Option<Named>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_millis: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replay_gain: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowQuery {
    item_id: Option<String>,
    previous_window_size: Option<usize>,
    upcoming_window_size: Option<usize>,
}

const SERVICE_NAME: &str = "DroppedNeedle";

impl Sonos {
    /// Let a speaker in: its token first, then the queue.
    async fn admit(&self, id: &str, headers: &HeaderMap) -> Result<(), Refusal> {
        if !authorized(&self.deps().crypto, id, headers) {
            return Err(Refusal::NotFound);
        }
        self.restore().await?;
        // A room that took it after everyone had given up would play it with
        // nobody to stop it.
        self.read(id, |playing, _| {
            !matches!(playing.queue.ended, Some((SonosEnd::Unreachable, _)))
        })
        .filter(|wanted| *wanted)
        .map(|_| ())
        .ok_or(Refusal::NotFound)
    }

    fn versions(&self, id: &str) -> Result<Versions, Refusal> {
        self.read(id, |playing, _| Versions {
            context_version: CONTEXT_VERSION,
            queue_version: playing.queue.version_name(),
        })
        .ok_or(Refusal::NotFound)
    }

    fn cover_signature(&self, id: &str, item: &str) -> String {
        let message = format!("{id}/{item}");
        sign_mac(&self.deps().crypto, COVER_PURPOSE, message.as_bytes(), 16)
    }

    fn window_item(
        &self,
        base: &str,
        id: &str,
        item: &Item,
        track: Option<&PlayerTrack>,
    ) -> WindowItem {
        let name = item.id.to_string();
        let media_url = format!("{base}/sonos/q/{id}/media/{name}");
        let Some(track) = track else {
            // It left the library meanwhile.
            return WindowItem {
                id: name,
                deleted: true,
                track: Track {
                    r#type: "track",
                    content_type: "audio/flac",
                    media_url,
                    ..Track::default()
                },
            };
        };
        let as_is = plays_as_is(track);
        WindowItem {
            deleted: item.deleted,
            track: Track {
                r#type: "track",
                name: track.title.clone(),
                content_type: content_type(track)
                    .filter(|_| as_is)
                    .unwrap_or("audio/flac"),
                media_url,
                image_url: Some(format!(
                    "{base}/sonos/q/{id}/cover/{name}?sig={}",
                    self.cover_signature(id, &name)
                )),
                artist: Some(Named {
                    name: track.artist_name.clone(),
                }),
                album: Some(Named {
                    name: track.album_title.clone(),
                }),
                duration_millis: track
                    .duration_seconds
                    .map(|seconds| (seconds * 1000.0) as i64),
                replay_gain: track.replaygain_track_gain,
            },
            id: name,
        }
    }

    async fn window(&self, id: &str, query: &WindowQuery) -> Result<ItemWindow, Refusal> {
        let wanted = query.item_id.as_deref().and_then(|item| item.parse().ok());
        // The version from the same moment as the songs: an edit may come next.
        let (items, from_start, to_end, queue_version) = self
            .read(id, |playing, _| {
                let window = playing.queue.window(
                    wanted,
                    query.previous_window_size.unwrap_or(WINDOW),
                    query.upcoming_window_size.unwrap_or(WINDOW),
                );
                (
                    window.items.to_vec(),
                    window.from_start,
                    window.to_end,
                    playing.queue.version_name(),
                )
            })
            .ok_or(Refusal::NotFound)?;
        let ids: Vec<String> = items.iter().map(|item| item.track.clone()).collect();
        let tracks = self.tracks(&ids).await?;
        let base = self.speaker_base().ok_or(Refusal::Later)?;
        Ok(ItemWindow {
            includes_beginning_of_queue: from_start,
            includes_end_of_queue: to_end,
            versions: Versions {
                context_version: CONTEXT_VERSION,
                queue_version,
            },
            items: items
                .iter()
                .map(|item| self.window_item(&base, id, item, tracks.get(&item.track)))
                .collect(),
        })
    }
}

async fn context(
    State(sonos): State<Sonos>,
    Path(queue): Path<String>,
    headers: HeaderMap,
) -> Response {
    answer(
        async {
            sonos.admit(&queue, &headers).await?;
            Ok(Json(Context {
                versions: sonos.versions(&queue)?,
                container: Container {
                    r#type: "playlist",
                    name: SERVICE_NAME,
                    service: Named {
                        name: SERVICE_NAME.to_owned(),
                    },
                },
                reports: Reports {
                    send_update_after_millis: 0,
                    periodic_interval_millis: 10_000,
                    send_playback_actions: false,
                },
                playback_policies: Policies {
                    can_skip: true,
                    limited_skips: false,
                    can_skip_to_item: true,
                    can_skip_back: true,
                    can_seek: true,
                    can_repeat: false,
                    can_repeat_one: false,
                    can_crossfade: true,
                    can_shuffle: false,
                },
            })
            .into_response())
        }
        .await,
    )
}

async fn item_window(
    State(sonos): State<Sonos>,
    Path(queue): Path<String>,
    ValidQuery(query): ValidQuery<WindowQuery>,
    headers: HeaderMap,
) -> Response {
    answer(
        async {
            sonos.admit(&queue, &headers).await?;
            Ok(Json(sonos.window(&queue, &query).await?).into_response())
        }
        .await,
    )
}

async fn version(
    State(sonos): State<Sonos>,
    Path(queue): Path<String>,
    headers: HeaderMap,
) -> Response {
    answer(
        async {
            sonos.admit(&queue, &headers).await?;
            Ok(Json(sonos.versions(&queue)?).into_response())
        }
        .await,
    )
}

// --- reports --------------------------------------------------------------------

#[derive(Deserialize)]
struct Played {
    #[serde(default)]
    items: Vec<PlayedItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayedItem {
    #[serde(default)]
    report_id: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    position_millis: i64,
    #[serde(default)]
    duration_played_millis: i64,
    #[serde(default)]
    time_since_playback_millis: i64,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

async fn time_played(
    State(sonos): State<Sonos>,
    Path(queue): Path<String>,
    request: Request,
) -> Response {
    if !authorized(&sonos.deps().crypto, &queue, request.headers()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let body = to_bytes(request.into_body(), MAX_BODY_BYTES).await;
    if let Ok(body) = body
        && let Ok(played) = serde_json::from_slice::<Played>(&body)
        && sonos.restore().await.is_ok()
    {
        for item in &played.items {
            sonos.reported(&queue, item).await;
        }
        sonos.keep_subscribed(&queue);
    }
    StatusCode::NO_CONTENT.into_response()
}

impl Sonos {
    /// A speaker says how far it got in a song. Counts the play once it is
    /// one, and notices what no event told.
    async fn reported(&self, id: &str, report: &PlayedItem) {
        let Ok(item) = report.id.parse::<u64>() else {
            return;
        };
        let found = self.read(id, |playing, _| {
            let track = playing.queue.item(item).map(|item| item.track.clone());
            track.map(|track| (playing.user.clone(), track))
        });
        let Some(Some((user, track))) = found else {
            return;
        };
        if let Some(error) = &report.error {
            tracing::warn!(track = %track, %error, "a sonos speaker could not play a song");
        }
        let library = &self.deps().library;
        let length = library
            .track(&track)
            .await
            .ok()
            .flatten()
            .and_then(|track| track.duration_seconds)
            .map_or(0, |seconds| (seconds * 1000.0) as i64);
        let played = meets_subsonic_threshold(report.duration_played_millis, length);
        let update = report.r#type == "update";
        let noticed = self.change(id, |playing, now| {
            let count = played && playing.counted.insert(report.report_id.clone());
            // A final report is about the song before, and an ended queue
            // stays ended.
            let here = update && !playing.over();
            let started = here
                && playing.queue.current != item
                && report.time_since_playback_millis < JUST_STARTED_MS
                && report.position_millis < JUST_STARTED_MS;
            let moved = started && playing.queue.now_at(item);
            let mut off = false;
            let as_known = playing.queue.current == item && playing.plays();
            if here && as_known {
                playing.heard_at = now;
                off = (playing.position(now) - report.position_millis).abs() > DRIFT_MS;
                playing.place(report.position_millis, now);
                playing.played_at = now;
            }
            // It says something else than what is kept: the room is asked,
            // and not for every report.
            let doubt = here && !as_known && now - playing.doubted_at > DOUBT_MS;
            if doubt {
                playing.doubted_at = now;
            }
            let at = now - report.time_since_playback_millis.max(0);
            (count.then_some(at), moved, off, doubt)
        });
        let Some((count, moved, off, doubt)) = noticed else {
            return;
        };
        if let Some(at) = count {
            self.deps()
                .playback
                .scrobble(&track, &user, Some((at / 1000) as f64));
        }
        if moved {
            self.ask(Work::Prepare(id.to_owned()));
        }
        if doubt {
            self.ask(Work::Look(id.to_owned()));
        }
        if moved || off {
            self.tell(id).await;
        }
    }
}

// --- songs and covers -------------------------------------------------------------

async fn media(
    State(sonos): State<Sonos>,
    Path((queue, item)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    answer(
        async {
            sonos.admit(&queue, &headers).await?;
            sonos
                .song(&queue, &item, &headers, method == Method::HEAD)
                .await
        }
        .await,
    )
}

impl Sonos {
    /// The song of an item, for its queue's owner: the file as it is, or
    /// converted.
    async fn song(
        &self,
        id: &str,
        item: &str,
        headers: &HeaderMap,
        head_only: bool,
    ) -> Result<Response, Refusal> {
        let item: u64 = item.parse().map_err(|_| Refusal::NotFound)?;
        let (user, track) = self
            .read(id, |playing, _| {
                let track = playing.queue.item(item)?.track.clone();
                Some((playing.user.clone(), track))
            })
            .flatten()
            .ok_or(Refusal::NotFound)?;
        let restricted = self.restricted(&user).await?.ok_or(Refusal::NotFound)?;
        let track = self
            .tracks(std::slice::from_ref(&track))
            .await?
            .remove(&track)
            .ok_or(Refusal::NotFound)?;
        let conditions = StreamConditions::from_headers(headers);
        if plays_as_is(&track) {
            let audio = self.deps().audio.for_caller(&user, restricted);
            let outcome = audio
                .play_jellyfin_conditional(
                    &track.id,
                    &StreamParams::original(),
                    conditions,
                    head_only,
                )
                .await;
            if matches!(outcome.status, 429 | 500) {
                return Err(Refusal::Later);
            }
            let mut response = Response::new(match outcome.body {
                AudioBody::Bytes(bytes) => Body::from(bytes),
                AudioBody::Live(live) => live.take().map_or_else(Body::empty, Body::from_stream),
            });
            *response.status_mut() =
                StatusCode::from_u16(outcome.status).unwrap_or(StatusCode::NOT_FOUND);
            for (name, value) in &outcome.headers {
                if let (Ok(name), Ok(value)) = (
                    header::HeaderName::try_from(name.as_str()),
                    HeaderValue::try_from(value.as_str()),
                ) {
                    response.headers_mut().insert(name, value);
                }
            }
            return Ok(response);
        }
        let media = self.converted(id, &user, restricted, &track).await?;
        let framed = match frame(media, conditions, head_only, false) {
            Ok(framed) => framed,
            Err(error) => {
                return Ok(droppedneedle_kernel::error::ApiError::from(error).into_response());
            }
        };
        let mut response = Response::new(match framed.body {
            FramedBody::Empty => Body::empty(),
            FramedBody::Bytes(bytes) => Body::from(bytes),
            FramedBody::Stream(chunks) => Body::from_stream(chunks),
        });
        *response.status_mut() = framed.status;
        *response.headers_mut() = framed.headers;
        Ok(response)
    }

    /// The converted file, waiting a while for the worker to finish it. The
    /// request does not convert by itself: a speaker that hangs up would
    /// throw the work away.
    async fn converted(
        &self,
        id: &str,
        user: &str,
        restricted: bool,
        track: &PlayerTrack,
    ) -> Result<StreamMedia, Refusal> {
        let target = Target::up_to_48k(track.sample_rate, track.bit_depth);
        for attempt in 0..CONVERSION_TRIES {
            let whole = &self.deps().whole;
            match whole.open(user, restricted, &track.id, target, false).await {
                Ok(media) => return Ok(media),
                Err(WholeError::Busy) => {}
                Err(WholeError::Failed(error)) => {
                    tracing::warn!(%error, "a converted song could not be read");
                }
                Err(WholeError::NotFound | WholeError::Unavailable) => {
                    return Err(Refusal::NotFound);
                }
            }
            if attempt == 0 {
                self.ask(Work::Convert {
                    queue: id.to_owned(),
                    track: track.id.clone(),
                });
            }
            tokio::time::sleep(CONVERSION_PAUSE).await;
        }
        Err(Refusal::Later)
    }
}

async fn cover(
    State(sonos): State<Sonos>,
    Path((queue, item)): Path<(String, String)>,
    request: Request,
) -> Response {
    let message = format!("{queue}/{item}");
    let signed = sig_of(request.uri().query()).is_some_and(|sig| {
        let crypto = &sonos.deps().crypto;
        verify_mac(crypto, COVER_PURPOSE, message.as_bytes(), 16, &sig)
    });
    if !signed {
        return StatusCode::NOT_FOUND.into_response();
    }
    let picture = async {
        sonos.restore().await?;
        let track = sonos
            .read(&queue, |playing, _| {
                let item = playing.queue.item(item.parse().ok()?)?;
                Some(item.track.clone())
            })
            .flatten()
            .ok_or(Refusal::NotFound)?;
        let library = &sonos.deps().library;
        let failed = |error| SonosError::Internal(format!("{error:?}"));
        let track = library.track(&track).await.map_err(failed)?;
        let track = track.ok_or(Refusal::NotFound)?;
        let picture = library.album_cover(&track.album_id, Some("500")).await;
        picture.map_err(failed)?.ok_or(Refusal::NotFound)
    };
    match picture.await {
        Ok((bytes, content_type)) if content_type.starts_with("image/") => (
            [
                (header::CONTENT_TYPE, content_type.as_str()),
                (header::CACHE_CONTROL, "public, max-age=86400"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response(),
        Ok(_) => StatusCode::NOT_FOUND.into_response(),
        Err(refusal) => refusal.into_response(),
    }
}
