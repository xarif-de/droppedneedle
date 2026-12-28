//! The remote's routes: connect an account, pick a room, play, command,
//! and change what comes next. Every answer about what plays is a
//! [`SonosPlayback`], the same one `sonos_changed` brings.

use axum::Json;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Redirect;
use droppedneedle_auth::session::middleware::effective_origin;
use droppedneedle_auth::{Admin, User};
use droppedneedle_kernel::error::ApiError;
use droppedneedle_kernel::events::{PlayQueueTrack, SonosPlayback};
use droppedneedle_kernel::extract::{ValidJson, ValidQuery};
use droppedneedle_kernel::mount::{Routes, routes};
use droppedneedle_providers::sonos::models::PlaybackState;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::control::{Command, Edit, Play};
use super::link::{SignInEnd, SonosLogin};
use super::{Sonos, SonosError};

/// Where Sonos sends a person back to, below this server's address.
const CALLBACK: &str = "/api/v3/sonos/callback";
/// Where Sonos sends its events, below the speaker address.
const EVENTS: &str = "/sonos/events";

/// Whether the caller can play on Sonos, and what plays there.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SonosStatus {
    /// An admin has set Sonos up on this server.
    pub available: bool,
    /// The caller's Sonos account.
    pub login: SonosLogin,
    /// The caller's newest queue, also for a day after it ended; null when
    /// there is none.
    pub playback: Option<SonosPlayback>,
}

/// Where to sign in at Sonos.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SonosSignIn {
    /// The page to open. It comes back to the profile page.
    pub auth_url: String,
}

/// What Sonos sends a person back with.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SonosCallbackQuery {
    /// Exchanged for the login.
    pub code: Option<String>,
    /// The sign-in this ends.
    pub state: Option<String>,
}

/// The addresses to register with the key at Sonos.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SonosAddresses {
    /// The redirect address, for signing in.
    pub redirect: String,
    /// The event callback address; null until this server has a stated
    /// `https` address.
    pub events: Option<String>,
}

/// A room, or several playing together.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SonosRoom {
    /// The household it is in.
    pub household_id: String,
    /// Names it for a play. It changes when rooms are grouped anew.
    pub group_id: String,
    /// The name Sonos shows, such as `Kitchen + 1`.
    pub name: String,
    /// It plays something now.
    pub playing: bool,
}

/// What to play in which room.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SonosPlay {
    /// The room's household.
    pub household_id: String,
    /// The room.
    pub group_id: String,
    /// Library track ids in play order, 1 to 1000.
    pub track_ids: Vec<String>,
    /// The first song's index in `track_ids`.
    #[serde(default)]
    pub start: usize,
    /// How far into it, milliseconds.
    #[serde(default)]
    pub position_ms: i64,
}

/// What plays after a play or an edit.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SonosPlayed {
    /// What plays now.
    pub playback: SonosPlayback,
    /// The songs left out: not in the library, not the caller's to play, or
    /// in a format the speakers do not take and this server cannot convert.
    pub left_out: Vec<String>,
}

/// One command to the room.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SonosCommand {
    /// Go on.
    Play,
    /// Pause.
    Pause,
    /// The next song.
    Next,
    /// The start of the song, or the one before when it has just begun.
    Previous,
    /// Another place in the song.
    Seek {
        /// Milliseconds from its start.
        position_ms: i64,
    },
    /// Another song of the queue.
    Jump {
        /// Its item.
        item_id: u64,
    },
    /// The room's volume.
    Volume {
        /// 0 to 100.
        volume: u8,
    },
    /// Louder or softer than it is, whatever that is.
    VolumeBy {
        /// -100 to 100.
        delta: i8,
    },
}

impl From<SonosCommand> for Command {
    fn from(command: SonosCommand) -> Self {
        match command {
            SonosCommand::Play => Self::Play,
            SonosCommand::Pause => Self::Pause,
            SonosCommand::Next => Self::Next,
            SonosCommand::Previous => Self::Previous,
            SonosCommand::Seek { position_ms } => Self::Seek(position_ms),
            SonosCommand::Jump { item_id } => Self::Jump(item_id),
            SonosCommand::Volume { volume } => Self::Volume(volume.min(100)),
            SonosCommand::VolumeBy { delta } => Self::VolumeBy(delta.clamp(-100, 100)),
        }
    }
}

/// The caller's newest queue.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SonosQueue {
    /// The queue, as `SonosPlayback` names it.
    pub queue_id: String,
    /// The edit this is from.
    pub queue_version: u64,
    /// The index in `items` of the song playing.
    pub index: usize,
    /// The songs, in play order.
    pub items: Vec<SonosQueueItem>,
    /// What the songs are, each once. A song that left the library is
    /// missing here.
    pub tracks: Vec<PlayQueueTrack>,
}

/// One place in the queue. The same song may be in it twice.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SonosQueueItem {
    /// Names the place, for a jump.
    pub item_id: u64,
    /// The library track.
    pub track_id: String,
}

/// The songs to come, in place of those there are.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SonosUpcoming {
    /// The queue this is for.
    pub queue_id: String,
    /// The item playing, as the caller knows it. A room that has moved on
    /// answers 409.
    pub after_item_id: u64,
    /// Library track ids in play order, at most 1000. Empty ends the queue
    /// with the song playing.
    pub track_ids: Vec<String>,
}

/// Songs to add.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SonosAdd {
    /// The queue this is for.
    pub queue_id: String,
    /// Library track ids in play order, 1 to 1000.
    pub track_ids: Vec<String>,
    /// Right after the song playing instead of at the end.
    #[serde(default)]
    pub next: bool,
}

impl Sonos {
    async fn played(&self, queue: &str, left_out: Vec<String>) -> Result<SonosPlayed, ApiError> {
        let playback = self.playback(queue).await;
        let playback = playback.ok_or(SonosError::NothingPlaying)?;
        Ok(SonosPlayed { playback, left_out })
    }

    /// Where Sonos sends the person of `request` back to.
    fn callback(&self, request: &Request) -> Result<String, ApiError> {
        let listener = &self.deps().listener;
        effective_origin(request, &listener.trusted_proxies)
            .map(|origin| format!("{}{}{CALLBACK}", origin.serialized(), listener.base_path))
            .ok_or_else(|| ApiError::invalid_input("This request names no address to come back to"))
    }
}

/// Whether you can play on Sonos, and what plays there.
#[utoipa::path(
    get,
    tag = "sonos",
    path = "/api/v3/sonos",
    responses(
        (status = 200, description = "The caller's side of Sonos", body = SonosStatus),
        (status = 401, description = "Not authenticated"),
    )
)]
pub async fn get_sonos(
    State(sonos): State<Sonos>,
    User(caller): User,
) -> Result<Json<SonosStatus>, ApiError> {
    if sonos.section().is_err() {
        return Ok(Json(SonosStatus {
            available: false,
            login: SonosLogin::None,
            playback: None,
        }));
    }
    let user = caller.user_id();
    Ok(Json(SonosStatus {
        available: true,
        login: sonos.login(user).await?,
        playback: sonos.current(user).await?,
    }))
}

/// Start connecting your Sonos account.
#[utoipa::path(
    get,
    tag = "sonos",
    path = "/api/v3/sonos/auth",
    responses(
        (status = 200, description = "The page to open", body = SonosSignIn),
        (status = 401, description = "Not authenticated"),
        (status = 409, description = "Sonos is not set up on this server"),
    )
)]
pub async fn get_sonos_auth(
    State(sonos): State<Sonos>,
    User(caller): User,
    request: Request,
) -> Result<Json<SonosSignIn>, ApiError> {
    let redirect_uri = sonos.callback(&request)?;
    let auth_url = sonos.sign_in(caller.user_id(), redirect_uri)?;
    Ok(Json(SonosSignIn { auth_url }))
}

/// Where Sonos sends a person back to. The sign-in it names says whose it
/// is, so it needs no session.
#[utoipa::path(
    get,
    tag = "sonos",
    path = "/api/v3/sonos/callback",
    params(SonosCallbackQuery),
    responses((status = 307, description = "Redirect to the profile page"))
)]
pub async fn sonos_callback(
    State(sonos): State<Sonos>,
    ValidQuery(query): ValidQuery<SonosCallbackQuery>,
) -> Redirect {
    let state = query.state.as_deref().unwrap_or_default();
    let ended = match sonos.signed_in(state, query.code.as_deref()).await {
        SignInEnd::Connected => "connected",
        SignInEnd::State => "error&reason=state",
        SignInEnd::Refused => "error",
    };
    let base = &sonos.deps().listener.base_path;
    Redirect::temporary(&format!("{base}/profile?sonos={ended}"))
}

/// Disconnect your Sonos account. What plays there is paused.
#[utoipa::path(
    delete,
    tag = "sonos",
    path = "/api/v3/me/connections/sonos",
    responses(
        (status = 204, description = "Disconnected, or never connected"),
        (status = 401, description = "Not authenticated"),
    )
)]
pub async fn unlink_sonos(
    State(sonos): State<Sonos>,
    User(caller): User,
) -> Result<StatusCode, ApiError> {
    sonos.unlink(caller.user_id()).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The addresses to register with this server's key at Sonos.
#[utoipa::path(
    get,
    tag = "sonos",
    path = "/api/v3/settings/sonos/addresses",
    responses(
        (status = 200, description = "The addresses", body = SonosAddresses),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "Not an admin"),
    )
)]
pub async fn get_sonos_addresses(
    State(sonos): State<Sonos>,
    _admin: Admin,
    request: Request,
) -> Result<Json<SonosAddresses>, ApiError> {
    Ok(Json(SonosAddresses {
        redirect: sonos.callback(&request)?,
        events: sonos.speaker_base().map(|base| format!("{base}{EVENTS}")),
    }))
}

/// Your Sonos rooms.
#[utoipa::path(
    get,
    tag = "sonos",
    path = "/api/v3/sonos/rooms",
    responses(
        (status = 200, description = "The rooms", body = Vec<SonosRoom>),
        (status = 401, description = "Not authenticated"),
        (status = 409, description = "No Sonos account is connected, or it has to be connected again"),
    )
)]
pub async fn get_sonos_rooms(
    State(sonos): State<Sonos>,
    User(caller): User,
) -> Result<Json<Vec<SonosRoom>>, ApiError> {
    let rooms = sonos.rooms(caller.user_id()).await?;
    Ok(Json(
        rooms
            .into_iter()
            .map(|(household_id, group)| SonosRoom {
                household_id,
                group_id: group.id,
                name: group.name,
                playing: group.playback_state == PlaybackState::Playing,
            })
            .collect(),
    ))
}

/// Play songs in a room, in place of what plays there and of what you
/// played before. Answers at once; `sonos_changed` tells when it sounds.
#[utoipa::path(
    post,
    tag = "sonos",
    path = "/api/v3/sonos/play",
    request_body = SonosPlay,
    responses(
        (status = 200, description = "It starts", body = SonosPlayed),
        (status = 400, description = "No songs, more than 1000, or a start outside them (INVALID_INPUT)"),
        (status = 401, description = "Not authenticated"),
        (status = 409, description = "No account connected, the room is gone, or none of the songs can be played there"),
    )
)]
pub async fn play_on_sonos(
    State(sonos): State<Sonos>,
    User(caller): User,
    ValidJson(body): ValidJson<SonosPlay>,
) -> Result<Json<SonosPlayed>, ApiError> {
    let play = Play {
        household: body.household_id,
        group: body.group_id,
        tracks: body.track_ids,
        start: body.start,
        position_ms: body.position_ms,
    };
    let (queue, left_out) = sonos.play(caller.user_id(), play).await?;
    Ok(Json(sonos.played(&queue, left_out).await?))
}

/// Stop playing in the room: it is paused and the queue is over. The answer
/// says where it stood.
#[utoipa::path(
    delete,
    tag = "sonos",
    path = "/api/v3/sonos/play",
    responses(
        (status = 200, description = "Where it stood", body = SonosPlayback),
        (status = 401, description = "Not authenticated"),
        (status = 409, description = "Nothing of yours plays on Sonos"),
    )
)]
pub async fn stop_sonos(
    State(sonos): State<Sonos>,
    User(caller): User,
) -> Result<Json<SonosPlayback>, ApiError> {
    let stood = sonos.stop(caller.user_id()).await?;
    Ok(Json(stood.ok_or(SonosError::NothingPlaying)?))
}

/// Tell the room to pause, go on, skip, seek or change its volume. A room
/// that plays something else by now is left alone.
#[utoipa::path(
    post,
    tag = "sonos",
    path = "/api/v3/sonos/command",
    request_body = SonosCommand,
    responses(
        (status = 200, description = "What it does now", body = SonosPlayback),
        (status = 400, description = "Not a command (INVALID_INPUT)"),
        (status = 401, description = "Not authenticated"),
        (status = 409, description = "Nothing of yours plays there, or it cannot do that now"),
    )
)]
pub async fn command_sonos(
    State(sonos): State<Sonos>,
    User(caller): User,
    ValidJson(command): ValidJson<SonosCommand>,
) -> Result<Json<SonosPlayback>, ApiError> {
    let queue = sonos.command(caller.user_id(), command.into()).await?;
    Ok(Json(sonos.played(&queue, Vec::new()).await?.playback))
}

/// Your newest Sonos queue with its songs.
#[utoipa::path(
    get,
    tag = "sonos",
    path = "/api/v3/sonos/queue",
    responses(
        (status = 200, description = "The queue", body = SonosQueue),
        (status = 401, description = "Not authenticated"),
        (status = 409, description = "There is none"),
    )
)]
pub async fn get_sonos_queue(
    State(sonos): State<Sonos>,
    User(caller): User,
) -> Result<Json<SonosQueue>, ApiError> {
    sonos.restore().await?;
    let id = sonos
        .latest(caller.user_id())
        .ok_or(SonosError::NothingPlaying)?;
    let mut queue = sonos
        .read(&id, |playing, _| SonosQueue {
            queue_id: playing.queue.id.clone(),
            queue_version: playing.queue.version,
            index: playing.queue.index(),
            items: playing
                .queue
                .songs()
                .map(|item| SonosQueueItem {
                    item_id: item.id,
                    track_id: item.track.clone(),
                })
                .collect(),
            tracks: Vec::new(),
        })
        .ok_or(SonosError::NothingPlaying)?;
    let mut ids: Vec<String> = queue
        .items
        .iter()
        .map(|item| item.track_id.clone())
        .collect();
    let mut tracks = sonos.tracks(&ids).await?;
    // Each once, in play order.
    ids.retain(|id| tracks.contains_key(id));
    queue.tracks = ids
        .iter()
        .filter_map(|id| tracks.remove(id))
        .map(PlayQueueTrack::from)
        .collect();
    Ok(Json(queue))
}

/// Put other songs in place of those to come.
#[utoipa::path(
    put,
    tag = "sonos",
    path = "/api/v3/sonos/queue/upcoming",
    request_body = SonosUpcoming,
    responses(
        (status = 200, description = "What plays now", body = SonosPlayed),
        (status = 400, description = "More than 1000 songs (INVALID_INPUT)"),
        (status = 401, description = "Not authenticated"),
        (status = 409, description = "The room has moved on, or plays another queue"),
    )
)]
pub async fn replace_sonos_upcoming(
    State(sonos): State<Sonos>,
    User(caller): User,
    ValidJson(body): ValidJson<SonosUpcoming>,
) -> Result<Json<SonosPlayed>, ApiError> {
    let edit = Edit::Replace {
        after: body.after_item_id,
        tracks: body.track_ids,
    };
    let left_out = sonos.edit(caller.user_id(), &body.queue_id, edit).await?;
    Ok(Json(sonos.played(&body.queue_id, left_out).await?))
}

/// Add songs, next or at the end.
#[utoipa::path(
    post,
    tag = "sonos",
    path = "/api/v3/sonos/queue/tracks",
    request_body = SonosAdd,
    responses(
        (status = 200, description = "What plays now", body = SonosPlayed),
        (status = 400, description = "No songs, or more than 1000 to come (INVALID_INPUT)"),
        (status = 401, description = "Not authenticated"),
        (status = 409, description = "The room plays another queue"),
    )
)]
pub async fn add_to_sonos_queue(
    State(sonos): State<Sonos>,
    User(caller): User,
    ValidJson(body): ValidJson<SonosAdd>,
) -> Result<Json<SonosPlayed>, ApiError> {
    let edit = Edit::Add {
        tracks: body.track_ids,
        next: body.next,
    };
    let left_out = sonos.edit(caller.user_id(), &body.queue_id, edit).await?;
    Ok(Json(sonos.played(&body.queue_id, left_out).await?))
}

/// The remote's routes, for anyone signed in; the addresses for admins.
pub fn routes() -> Routes<Sonos> {
    Routes::new()
        .public(routes!(sonos_callback))
        .user(routes!(get_sonos))
        .user(routes!(get_sonos_auth))
        .user(routes!(unlink_sonos))
        .user(routes!(get_sonos_rooms))
        .user(routes!(play_on_sonos, stop_sonos))
        .user(routes!(command_sonos))
        .user(routes!(get_sonos_queue))
        .user(routes!(replace_sonos_upcoming))
        .user(routes!(add_to_sonos_queue))
        .admin(routes!(get_sonos_addresses))
}
