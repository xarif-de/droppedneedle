//! Sonos: a person's rooms play their library, and every page and app of
//! theirs is a remote for it.
//!
//! The server holds the queue ([`queue`]) and hands a room its address. From
//! then on the speakers fetch the queue and the songs from here by
//! themselves ([`speaker`]), so nothing has to stay open for the music to go
//! on. What the room does comes back as signed events ([`events`]) and with
//! the speakers' own reports; [`control`] sends the commands, through Sonos'
//! cloud, and [`http`] is the remote's side of it all.
//!
//! **Two keys.** The server's admin registers a control integration at Sonos
//! and enters its key; each person then signs in to their own Sonos account
//! ([`link`]). Without a key there is no Sonos anywhere.
//!
//! **Whose room.** An account has one queue at a time. Whoever starts
//! something in a room takes it over: the queue that played there is over
//! ([`SonosEnd::TakenOver`]) and is never forced back. Commands go to this
//! server's own session wherever Sonos has one for them, and before one that
//! only a whole room takes the room is asked what it plays, so nobody else's
//! music is ever touched.
//!
//! **What is kept.** Queues live in memory and are written, sealed, to the
//! owner's `user_connections` rows when they start, change and end. Where a
//! room is in its queue is not written: after a restart the speakers say.
//!
//! **Address.** Speakers reach the server over the internet at an `https`
//! address, at TLS 1.2. It may be another one than the web page's.

mod control;
mod events;
mod http;
mod link;
mod queue;
mod speaker;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::http::StatusCode;
use droppedneedle_auth::sqlite::UserConnections;
use droppedneedle_auth::users::UsersDeps;
use droppedneedle_catalog::local::player::PlayerTrack;
use droppedneedle_kernel::db::{Db, DbError};
use droppedneedle_kernel::error::{ApiError, CONFLICT};
use droppedneedle_kernel::events::{SonosChanged, SonosEnd, SonosPlayback, SonosState, UserNotice};
use droppedneedle_kernel::jobs::{AlreadyRunning, Supervisor};
use droppedneedle_kernel::runtime_config::secret_sections::SonosSettings;
use droppedneedle_kernel::runtime_config::{Crypto, Plain};
use droppedneedle_media::MediaEngine;
use droppedneedle_media::stream::engine::Conversion;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::library::CompatLibrary;
use crate::playback::CompatPlayback;
use crate::settings::LiveSettings;
use crate::setup::{CompatAudio, SonosParts};
use crate::shared::address::{ListenerConfig, share_address};

pub use http::routes;
pub(crate) use speaker::routes as speaker_routes;

use link::Logins;
use queue::Queue;

/// Everything the speakers and Sonos' cloud ask for is below this.
pub const SPEAKER_PATHS: &str = "/sonos/";
/// The Sonos worker's name on the supervisor.
pub const JOB_NAME: &str = "sonos";
/// The device a room's presence names.
pub(crate) const DEVICE: &str = "sonos";
/// The `user_connections` service the queues are kept under.
const QUEUE_SERVICE: &str = "sonos_queue";
/// A room silent this long no longer counts as the person's player.
const DORMANT_AFTER_MS: i64 = 30 * 60 * 1000;
/// How long an ended queue is kept: a speaker's last report comes late, and
/// a remote may go on where it stopped.
const KEEP_ENDED_MS: i64 = 24 * 60 * 60 * 1000;
/// Queues kept per account, the one playing included.
const KEPT_QUEUES: usize = 3;
/// Work waiting for the worker at most.
const WORK_BACKLOG: usize = 256;

/// What the Sonos remote is built from.
pub struct SonosDeps {
    /// The database, for the kept rows.
    pub db: Db,
    /// Accounts, for a queue owner's library.
    pub users: UsersDeps,
    /// Seals the rows and signs the speakers' addresses.
    pub crypto: Arc<Crypto>,
    /// Counts plays and shows presence.
    pub playback: CompatPlayback,
    /// Original files.
    pub audio: CompatAudio,
    /// Whether conversion is on.
    pub engine: Arc<MediaEngine>,
    /// Tracks and covers.
    pub library: CompatLibrary,
    /// The stated public addresses.
    pub settings: LiveSettings,
    /// This server's base path.
    pub listener: ListenerConfig,
    /// The Sonos cloud, settings and what else only this needs.
    pub parts: SonosParts,
}

/// The Sonos remote. Cheap to clone.
#[derive(Clone)]
pub struct Sonos(Arc<Inner>);

struct Inner {
    deps: SonosDeps,
    rows: UserConnections,
    logins: Logins,
    queues: Mutex<HashMap<String, Playing>>,
    restored: AsyncMutex<bool>,
    /// One command or start at a time per account.
    lanes: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// One write at a time per account, so the newest state lands last.
    writes: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    rev: AtomicI64,
    work: mpsc::Sender<Work>,
    inbox: Mutex<Option<mpsc::Receiver<Work>>>,
}

/// What the worker does, beside the request that asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Work {
    /// Hand a room its queue.
    Start { queue: String, position_ms: i64 },
    /// Ask a room what it plays.
    Look(String),
    /// Find a room again that was grouped anew.
    Regroup(String),
    /// Ask for a room's events anew.
    Subscribe(String),
    /// Tell the speaker its queue changed.
    Refresh(String),
    /// Convert what comes next.
    Prepare(String),
    /// Go to an item once it is converted.
    Skip {
        queue: String,
        item: u64,
        play: bool,
    },
    /// Convert one track a speaker waits for.
    Convert { queue: String, track: String },
}

/// A queue and what its room does.
struct Playing {
    user: String,
    queue: Queue,
    state: SonosState,
    position_ms: i64,
    /// When `position_ms` was so.
    position_at: i64,
    volume: Option<u8>,
    /// When it last played, for [`DORMANT_AFTER_MS`].
    played_at: i64,
    /// When the room was last heard of.
    heard_at: i64,
    /// When its events were last asked for.
    subscribed_at: i64,
    /// When the room took the queue; none while it is being handed over.
    loaded_at: Option<i64>,
    /// When it was last handed over, or about to be.
    started_at: i64,
    /// The room has reported this queue once.
    confirmed: bool,
    /// The room itself said what is kept here, since the server started and
    /// since the queue was last handed over.
    sure: bool,
    /// Its room is being looked for.
    sought: bool,
    /// The queue that may still sound until this one is handed over.
    before: Option<String>,
    /// When its reports last did not fit.
    doubted_at: i64,
    /// The item a skip waits to go to, while it is converted.
    wanted: Option<u64>,
    /// The room could not play the song it is on.
    failed: bool,
    /// Plays counted, by the speaker's report id.
    counted: HashSet<String>,
    /// The newest event number per kind of event.
    seen: HashMap<String, i64>,
    rev: i64,
}

impl Playing {
    fn new(user: String, queue: Queue, state: SonosState, now: i64) -> Self {
        Self {
            user,
            queue,
            state,
            position_ms: 0,
            position_at: now,
            volume: None,
            played_at: now,
            heard_at: 0,
            subscribed_at: 0,
            loaded_at: None,
            started_at: now,
            confirmed: false,
            sure: false,
            sought: false,
            before: None,
            doubted_at: 0,
            wanted: None,
            failed: false,
            counted: HashSet::new(),
            seen: HashMap::new(),
            rev: 0,
        }
    }

    fn over(&self) -> bool {
        self.queue.ended.is_some()
    }

    fn plays(&self) -> bool {
        matches!(self.state, SonosState::Playing)
    }

    /// Where the song is at `now`.
    fn position(&self, now: i64) -> i64 {
        if self.plays() {
            self.position_ms + (now - self.position_at).max(0)
        } else {
            self.position_ms
        }
    }

    fn place(&mut self, position_ms: i64, now: i64) {
        self.position_ms = position_ms.max(0);
        self.position_at = now;
    }

    /// The room lost it and is handed it again, where it stood.
    fn start_anew(&mut self, now: i64) {
        let position = self.position(now);
        self.place(position, now);
        self.state = SonosState::Starting;
        self.started_at = now;
        self.loaded_at = None;
        self.confirmed = false;
        self.sure = false;
        self.failed = false;
    }

    fn end(&mut self, why: SonosEnd, now: i64) {
        if self.queue.ended.is_none() {
            let position = self.position(now);
            self.place(position, now);
            self.queue.ended = Some((why, now));
            self.state = SonosState::Ended;
        }
    }
}

/// Why something did not work, in the words a remote shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SonosError {
    /// The admin has not set Sonos up, or turned it off.
    NotSetUp,
    /// No `https` address is stated the speakers could reach.
    NoAddress,
    /// The person has no Sonos login.
    NotLinked,
    /// Sonos no longer accepts the login.
    LoginExpired,
    /// Nothing plays.
    NothingPlaying,
    /// Something else plays in the room now.
    TakenOver,
    /// The queue changed since the remote read it.
    Stale,
    /// There is no song after this one.
    LastSong,
    /// None of the songs can be played there.
    NothingPlayable,
    /// The room is not there.
    RoomGone,
    /// The speaker cannot do that right now.
    NotNow,
    /// Sonos did not answer.
    Unreachable(droppedneedle_providers::ProviderError),
    /// The request itself is wrong.
    Invalid(&'static str),
    /// Our own fault. Text for the log only.
    Internal(String),
}

impl From<SonosError> for ApiError {
    fn from(error: SonosError) -> Self {
        let conflict = |code, message: &str| Self::new(StatusCode::CONFLICT, code, message);
        match error {
            SonosError::NotSetUp => {
                Self::provider_not_configured("sonos", "Sonos is not set up on this server.")
            }
            SonosError::NoAddress => conflict(
                "SONOS_NO_ADDRESS",
                "Speakers cannot reach this server: an admin has to state an https address for it.",
            ),
            SonosError::NotLinked => {
                conflict("SONOS_NOT_LINKED", "Connect your Sonos account first.")
            }
            SonosError::LoginExpired => conflict(
                "SONOS_LOGIN_EXPIRED",
                "Sonos no longer accepts the login. Connect your Sonos account again.",
            ),
            SonosError::NothingPlaying => conflict(
                "SONOS_NOTHING_PLAYING",
                "Nothing of yours plays on Sonos right now.",
            ),
            SonosError::TakenOver => {
                conflict("SONOS_TAKEN_OVER", "Something else plays in that room now.")
            }
            SonosError::Stale => conflict(CONFLICT, "The queue changed meanwhile."),
            SonosError::LastSong => conflict("SONOS_LAST_SONG", "That was the last song."),
            SonosError::NothingPlayable => conflict(
                "SONOS_NOTHING_PLAYABLE",
                "None of these songs can be played on Sonos.",
            ),
            SonosError::RoomGone => {
                conflict("SONOS_ROOM_GONE", "That room is not there right now.")
            }
            SonosError::NotNow => {
                conflict("SONOS_NOT_NOW", "The speaker cannot do that right now.")
            }
            SonosError::Unreachable(cause) => Self::from(cause),
            SonosError::Invalid(message) => Self::invalid_input(message),
            SonosError::Internal(cause) => Self::internal(cause),
        }
    }
}

impl From<droppedneedle_providers::ProviderError> for SonosError {
    fn from(error: droppedneedle_providers::ProviderError) -> Self {
        use droppedneedle_providers::sonos::{gone, refused_for_now};
        if refused_for_now(&error) {
            Self::NotNow
        } else if gone(&error) {
            Self::RoomGone
        } else {
            Self::Unreachable(error)
        }
    }
}

impl std::ops::Deref for SonosDeps {
    type Target = SonosParts;

    fn deref(&self) -> &SonosParts {
        &self.parts
    }
}

impl Sonos {
    /// The remote over `deps`. Nothing runs before [`Sonos::start`].
    pub fn new(deps: SonosDeps) -> Self {
        let (work, inbox) = mpsc::channel(WORK_BACKLOG);
        let rows = UserConnections::new(deps.db.clone(), deps.clock.clone());
        Self(Arc::new(Inner {
            logins: Logins::default(),
            rows,
            deps,
            queues: Mutex::default(),
            restored: AsyncMutex::new(false),
            lanes: Mutex::default(),
            writes: Mutex::default(),
            rev: AtomicI64::new(0),
            work,
            inbox: Mutex::new(Some(inbox)),
        }))
    }

    /// Start the worker on `supervisor`.
    ///
    /// # Errors
    ///
    /// It runs already.
    pub fn start(&self, supervisor: &Supervisor) -> Result<(), AlreadyRunning> {
        let sonos = self.clone();
        supervisor.one_shot(JOB_NAME, move |ctx| async move {
            sonos.work_through(ctx.token().clone()).await;
            Ok(())
        })
    }

    fn deps(&self) -> &SonosDeps {
        &self.0.deps
    }

    fn now(&self) -> i64 {
        self.deps().clock.now_ms()
    }

    /// The section, once an admin has filled it in and switched it on.
    fn section(&self) -> Result<Arc<Plain<SonosSettings>>, SonosError> {
        self.deps()
            .section
            .get()
            .ok()
            .filter(|section| section.is_ready())
            .ok_or(SonosError::NotSetUp)
    }

    /// The address the speakers reach this server at, base path included.
    fn speaker_base(&self) -> Option<String> {
        let deps = self.deps();
        let stated = deps.section.get().ok()?.speaker_address.clone();
        if stated.is_empty() {
            return share_address(&deps.settings, &deps.listener, None);
        }
        Some(format!("{stated}{}", deps.listener.base_path))
    }

    fn queues(&self) -> MutexGuard<'_, HashMap<String, Playing>> {
        self.0.queues.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the kept queues into memory, once.
    async fn restore(&self) -> Result<(), SonosError> {
        let mut restored = self.0.restored.lock().await;
        if *restored {
            return Ok(());
        }
        let rows = self
            .deps()
            .db
            .read("compat.sonos.queues", |conn| {
                conn.prepare(crate::sql::SONOS_QUEUES.text())?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<(String, String)>>>()
                    .map_err(DbError::from)
            })
            .await
            .map_err(|error| SonosError::Internal(error.to_string()))?;
        let now = self.now();
        let mut queues = self.queues();
        for (user, sealed) in rows {
            let kept = self
                .deps()
                .crypto
                .decrypt(&sealed)
                .ok()
                .and_then(|plain| serde_json::from_str::<Vec<Queue>>(&plain).ok());
            // A row that no longer opens is replaced by the next play.
            for queue in kept.unwrap_or_default() {
                let mut playing = Playing::new(
                    user.clone(),
                    queue,
                    // The speaker is asked before anyone is told.
                    SonosState::Paused,
                    now,
                );
                if playing.over() {
                    playing.state = SonosState::Ended;
                } else if playing.queue.session.is_some() {
                    playing.loaded_at = Some(playing.queue.created_at);
                    playing.confirmed = true;
                } else {
                    // The server stopped while handing it over.
                    playing.end(SonosEnd::Unreachable, now);
                }
                playing.rev = self.next_rev();
                queues.insert(playing.queue.id.clone(), playing);
            }
        }
        *restored = true;
        Ok(())
    }

    fn next_rev(&self) -> i64 {
        let now = self.now();
        let step = |last: i64| Some(now.max(last + 1));
        match self
            .0
            .rev
            .try_update(Ordering::SeqCst, Ordering::SeqCst, step)
        {
            Ok(last) | Err(last) => now.max(last + 1),
        }
    }

    /// Change a queue. `None` when it is not kept any more.
    fn change<T>(&self, queue: &str, change: impl FnOnce(&mut Playing, i64) -> T) -> Option<T> {
        let now = self.now();
        let rev = self.next_rev();
        let mut queues = self.queues();
        let playing = queues.get_mut(queue)?;
        playing.rev = rev;
        Some(change(playing, now))
    }

    /// Read a queue without changing it.
    fn read<T>(&self, queue: &str, read: impl FnOnce(&Playing, i64) -> T) -> Option<T> {
        let now = self.now();
        self.queues().get(queue).map(|playing| read(playing, now))
    }

    /// The account's newest queue, over or not.
    fn latest(&self, user: &str) -> Option<String> {
        self.queues()
            .values()
            .filter(|playing| playing.user == user)
            .max_by_key(|playing| playing.queue.created_at)
            .map(|playing| playing.queue.id.clone())
    }

    /// The account's queue while it is not over.
    fn active(&self, user: &str) -> Result<String, SonosError> {
        self.queues()
            .values()
            .filter(|playing| playing.user == user && !playing.over())
            .max_by_key(|playing| playing.queue.created_at)
            .map(|playing| playing.queue.id.clone())
            .ok_or(SonosError::NothingPlaying)
    }

    fn turn(
        turns: &Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
        user: &str,
    ) -> Arc<AsyncMutex<()>> {
        let mut turns = turns.lock().unwrap_or_else(PoisonError::into_inner);
        turns.retain(|_, turn| Arc::strong_count(turn) > 1);
        Arc::clone(turns.entry(user.to_owned()).or_default())
    }

    fn lane(&self, user: &str) -> Arc<AsyncMutex<()>> {
        Self::turn(&self.0.lanes, user)
    }

    /// Write an account's queues, dropping those no longer needed.
    async fn save(&self, user: &str) -> Result<(), SonosError> {
        let turn = Self::turn(&self.0.writes, user);
        let _turn = turn.lock().await;
        let now = self.now();
        let kept: Vec<Queue> = {
            let mut queues = self.queues();
            let mut own: Vec<Queue> = queues
                .values()
                .filter(|playing| playing.user == user)
                .map(|playing| playing.queue.clone())
                .collect();
            own.sort_by_key(|queue| std::cmp::Reverse(queue.created_at));
            let mut place = 0;
            own.retain(|queue| {
                place += 1;
                let old = queue
                    .ended
                    .is_some_and(|(_, at)| now - at > KEEP_ENDED_MS || place > KEPT_QUEUES);
                if old {
                    queues.remove(&queue.id);
                }
                !old
            });
            own
        };
        let sealed = serde_json::to_string(&kept)
            .map_err(|error| error.to_string())
            .and_then(|plain| {
                self.deps()
                    .crypto
                    .encrypt(&plain)
                    .map_err(|error| error.to_string())
            })
            .map_err(SonosError::Internal)?;
        self.0
            .rows
            .save(user, QUEUE_SERVICE, &sealed)
            .await
            .map_err(|error| SonosError::Internal(error.to_string()))
    }

    /// Hand the worker something to do. Work it has no room for is left:
    /// the next event or remote asks again. Answers whether it was taken.
    fn ask(&self, work: Work) -> bool {
        let asked = self.0.work.try_send(work);
        if let Err(error) = &asked {
            tracing::warn!(%error, "sonos work left undone");
        }
        asked.is_ok()
    }

    /// A queue as the remotes show it.
    async fn playback(&self, queue: &str) -> Option<SonosPlayback> {
        let track = self.read(queue, |playing, _| {
            playing.queue.playing().map(|item| item.track.clone())
        })?;
        let track = match track {
            Some(id) => self
                .deps()
                .library
                .track(&id)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(?error, "sonos track not read");
                    None
                }),
            None => None,
        };
        self.read(queue, |playing, now| {
            // The song may have changed while its track was read; the change
            // sends an answer of its own.
            let queue = &playing.queue;
            let track =
                track.filter(|track| queue.playing().is_some_and(|item| item.track == track.id));
            let length = track
                .as_ref()
                .and_then(|track| track.duration_seconds)
                .map(|seconds| (seconds * 1000.0) as i64);
            let position = playing.position(now);
            SonosPlayback {
                queue_id: queue.id.clone(),
                room: queue.room.clone(),
                household_id: queue.household.clone(),
                group_id: queue.group.clone(),
                state: playing.state,
                dormant: !playing.over()
                    && !playing.plays()
                    && now - playing.played_at > DORMANT_AFTER_MS,
                ended_by: queue.ended.map(|(why, _)| why),
                failed: playing.failed,
                item_id: queue.current,
                track: track.map(Into::into),
                index: queue.index(),
                count: queue.songs().count(),
                position_ms: length.map_or(position, |length| position.min(length)),
                now_ms: now,
                volume: playing.volume,
                queue_version: queue.version,
                rev: playing.rev,
            }
        })
    }

    /// Tell the account's pages and apps, and show or clear its presence.
    async fn tell(&self, queue: &str) {
        let Some(playback) = self.playback(queue).await else {
            return;
        };
        let Some(user) = self.read(queue, |playing, _| playing.user.clone()) else {
            return;
        };
        let playback_of = &self.deps().playback;
        match (&playback.track, playback.state) {
            (Some(track), SonosState::Playing | SonosState::Paused) => {
                playback_of.now_playing(
                    crate::playback::Reporter::Subsonic,
                    &track.id,
                    &user,
                    Some("Sonos"),
                    Some(playback.position_ms),
                    playback.state == SonosState::Paused,
                );
            }
            (_, SonosState::Ended) => playback_of.clear_presence(&user),
            _ => {}
        }
        self.deps().events.notify(
            &user,
            UserNotice::SonosChanged(Box::new(SonosChanged { playback })),
        );
    }

    /// The library tracks among `ids`, by id.
    async fn tracks(&self, ids: &[String]) -> Result<HashMap<String, PlayerTrack>, SonosError> {
        let view = droppedneedle_catalog::local::view::LibraryView::everything();
        let mut found = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(500) {
            let tracks = self
                .deps()
                .library
                .tracks_by_ids(&view, chunk)
                .await
                .map_err(|error| SonosError::Internal(format!("{error:?}")))?;
            found.extend(tracks.into_iter().map(|track| (track.id.clone(), track)));
        }
        Ok(found)
    }

    /// Whether a file the speakers do not take can be converted now.
    fn converts(&self) -> bool {
        self.deps().whole.available() && self.deps().engine.conversion() == Some(Conversion::On)
    }

    /// Whether `user` may play only what their library holds approved, or
    /// `None` once the account is gone.
    async fn restricted(&self, user: &str) -> Result<Option<bool>, SonosError> {
        let record = self
            .deps()
            .users
            .users
            .get_by_id(user)
            .await
            .map_err(|error| SonosError::Internal(error.to_string()))?;
        Ok(record.map(|record| record.library.restricted(record.role)))
    }
}
