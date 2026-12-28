//! The remote's commands and the work behind them, through Sonos' cloud.

use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;

use droppedneedle_catalog::local::player::PlayerTrack;
use droppedneedle_kernel::events::{SonosEnd, SonosPlayback, SonosState};
use droppedneedle_kernel::jobs::CancellationToken;
use droppedneedle_media::stream::whole::{Target, WholeError};
use droppedneedle_providers::sonos::models::{Group, PlaybackState, PlaybackStatus};
use droppedneedle_providers::sonos::{LoadCloudQueue, Transport};

use super::queue::{MAX_SONGS, Queue};
use super::speaker::{authorization, plays_as_is};
use super::{Playing, Sonos, SonosError, Work};

/// This app, as a session names it.
const APP_ID: &str = "org.droppedneedle";
/// Songs converted ahead of the one playing.
const AHEAD: usize = 2;
/// After a load, a room may still report what it played before.
const SETTLE_MS: i64 = 10 * 1000;
/// A room silent this long is asked when someone looks.
const ASK_AFTER_MS: i64 = 25 * 1000;
/// Events stop after about three days; they are asked for anew after two.
const SUBSCRIBE_AFTER_MS: i64 = 2 * 24 * 60 * 60 * 1000;
/// "Previous" further into a song than this starts it over.
const START_OVER_MS: i64 = 3 * 1000;
/// Longest a room gets to take its queue, once the first song is ready.
const TAKE_WITHIN: Duration = Duration::from_secs(60);
/// A queue still starting after this long was lost on the way.
const START_WITHIN_MS: i64 = 4 * 60 * 1000;
/// Tries to find a room again while Sonos does not say clearly where it is.
const REGROUP_TRIES: u32 = 5;
const REGROUP_PAUSE: Duration = Duration::from_secs(1);

/// What to play where.
pub(super) struct Play {
    pub household: String,
    pub group: String,
    pub tracks: Vec<String>,
    pub start: usize,
    pub position_ms: i64,
}

/// A change to the songs to come.
pub(super) enum Edit {
    /// Put these in place of everything after the item playing, which has to
    /// be this one.
    Replace { after: u64, tracks: Vec<String> },
    /// Add these, right after the song playing or at the end.
    Add { tracks: Vec<String>, next: bool },
}

/// One command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Play,
    Pause,
    Next,
    Previous,
    Seek(i64),
    Jump(u64),
    Volume(u8),
    VolumeBy(i8),
}

/// Whether a room plays the queue it was handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Whose {
    Ours,
    /// Someone else's music.
    Foreign,
    /// It does not say, as after a restart of the speaker.
    Unknown,
}

fn whose(queue: &Queue, status: &PlaybackStatus) -> Whose {
    let version = status.queue_version.as_deref().filter(|v| !v.is_empty());
    match version {
        Some(_) if queue.is_ours(version) => Whose::Ours,
        Some(_) => Whose::Foreign,
        None if status.playback_state == PlaybackState::Playing => Whose::Foreign,
        None => Whose::Unknown,
    }
}

impl Sonos {
    // --- the worker ---------------------------------------------------------

    /// Do what is asked until `stop`. Work for different rooms runs side by
    /// side; commands and starts of one account wait for each other.
    pub(super) async fn work_through(&self, stop: CancellationToken) {
        let inbox = self
            .0
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(mut inbox) = inbox else {
            return;
        };
        let mut running = FuturesUnordered::new();
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                work = inbox.recv() => match work {
                    Some(work) => running.push(self.run(work)),
                    None => return,
                },
                Some(()) = running.next() => {}
            }
        }
    }

    async fn run(&self, work: Work) {
        match work {
            Work::Start { queue, position_ms } => self.start_queue(&queue, position_ms).await,
            Work::Look(queue) => {
                let _ = self.look(&queue).await;
            }
            Work::Regroup(queue) => self.regroup(&queue).await,
            Work::Skip { queue, item, play } => self.skip_once_ready(&queue, item, play).await,
            Work::Subscribe(queue) => self.subscribe(&queue).await,
            Work::Refresh(queue) => self.refresh(&queue).await,
            Work::Prepare(queue) => self.prepare(&queue).await,
            Work::Convert { queue, track } => {
                let user = self.read(&queue, |playing, _| playing.user.clone());
                if let Some(user) = user
                    && let Ok(Some(track)) = self.deps().library.track(&track).await
                {
                    self.convert(&user, &track).await;
                }
            }
        }
    }

    // --- playing ------------------------------------------------------------

    /// The rooms of every household of `user`.
    pub(super) async fn rooms(&self, user: &str) -> Result<Vec<(String, Group)>, SonosError> {
        self.section()?;
        let client = &self.deps().client;
        let households = self
            .with_token(user, |token| async move { client.households(&token).await })
            .await?;
        let mut rooms = Vec::new();
        for household in households {
            let id = &household.id;
            let groups = self
                .with_token(user, |token| async move { client.groups(&token, id).await })
                .await?;
            rooms.extend(
                groups
                    .into_iter()
                    .map(|group| (household.id.clone(), group)),
            );
        }
        Ok(rooms)
    }

    /// Whether the speakers can be given `track`, converted if need be.
    fn playable(&self, track: &PlayerTrack) -> bool {
        plays_as_is(track) || self.converts()
    }

    /// `ids` split into what `user` can play on Sonos and what not.
    async fn sort_out(
        &self,
        user: &str,
        ids: Vec<String>,
    ) -> Result<(Vec<String>, Vec<String>), SonosError> {
        if ids.is_empty() {
            return Err(SonosError::Invalid("Name at least one song."));
        }
        if ids.len() > MAX_SONGS {
            return Err(SonosError::Invalid("That is more than 1000 songs."));
        }
        let found = self.tracks(&ids).await?;
        let allowed = match self.restricted(user).await? {
            Some(true) => Some(
                self.deps()
                    .whole
                    .may_play(user, &ids)
                    .await
                    .map_err(SonosError::Internal)?,
            ),
            _ => None,
        };
        Ok(ids.into_iter().partition(|id| {
            found.get(id).is_some_and(|track| self.playable(track))
                && allowed.as_ref().is_none_or(|allowed| allowed.contains(id))
        }))
    }

    /// Start a new queue in a room. Answers as soon as the room is found and
    /// the queue kept; the worker hands it over.
    pub(super) async fn play(
        &self,
        user: &str,
        play: Play,
    ) -> Result<(String, Vec<String>), SonosError> {
        self.restore().await?;
        self.section()?;
        self.speaker_base().ok_or(SonosError::NoAddress)?;
        if play.start >= play.tracks.len() {
            return Err(SonosError::Invalid("The first song is not in the list."));
        }
        let wanted = play.tracks.clone();
        let (tracks, left_out) = self.sort_out(user, play.tracks).await?;
        // Start where asked, or at the first playable song after it.
        let skipped = wanted[..play.start]
            .iter()
            .filter(|id| !left_out.contains(id))
            .count();
        if skipped >= tracks.len() {
            return Err(SonosError::NothingPlayable);
        }
        let as_asked = tracks.get(skipped) == wanted.get(play.start);
        let (client, household) = (&self.deps().client, &play.household);
        let group = self
            .with_token(user, |token| async move {
                client.groups(&token, household).await
            })
            .await?
            .into_iter()
            .find(|group| group.id == play.group)
            .ok_or(SonosError::RoomGone)?;

        let lane = self.lane(user);
        let _lane = lane.lock().await;
        let now = self.now();
        let mut queue = Queue {
            id: self.deps().ids.new_id().replace('-', ""),
            household: play.household,
            group: group.id,
            room: group.name,
            players: group.player_ids,
            session: None,
            version: 1,
            next_id: 1,
            items: Vec::new(),
            current: 1 + skipped as u64,
            created_at: now,
            ended: None,
        };
        queue.append(tracks);
        let id = queue.id.clone();
        let position_ms = if as_asked { play.position_ms.max(0) } else { 0 };
        let before = self.active(user).ok().and_then(|last| {
            self.change(&last, |playing, now| {
                playing.end(SonosEnd::Replaced, now);
                // Two plays in one millisecond keep their order.
                queue.created_at = queue.created_at.max(playing.queue.created_at + 1);
                // One that never sounded leaves what it was to follow.
                if playing.loaded_at.is_some() {
                    Some(last.clone())
                } else {
                    playing.before.take()
                }
            })
            .flatten()
        });
        let mut playing = Playing::new(user.to_owned(), queue, SonosState::Starting, now);
        playing.place(position_ms, now);
        playing.heard_at = now;
        playing.before = before;
        playing.rev = self.next_rev();
        self.queues().insert(id.clone(), playing);
        // Nothing waits between the two, so a remote that hangs up here
        // leaves no queue nobody starts. The worker writes it down.
        let taken = self.ask(Work::Start {
            queue: id.clone(),
            position_ms,
        });
        if !taken {
            self.finish(&id, SonosEnd::Unreachable).await;
            return Err(SonosError::NotNow);
        }
        self.tell(&id).await;
        Ok((id, left_out))
    }

    /// Hand a room its queue. A queue that is over by the time its turn
    /// comes was replaced or stopped and is left alone.
    async fn start_queue(&self, id: &str, position_ms: i64) {
        let Some(user) = self.read(id, |playing, _| playing.user.clone()) else {
            return;
        };
        if let Err(error) = self.save(&user).await {
            tracing::warn!(?error, "a new sonos queue was not kept");
        }
        // Before the lane: a conversion may take a minute, and whatever the
        // person presses meanwhile must not wait for it.
        self.make_ready(id, None).await;
        let lane = self.lane(&user);
        let _lane = lane.lock().await;
        if self.read(id, |playing, _| playing.over()) != Some(false) {
            return;
        }
        let before = self
            .change(id, |playing, _| playing.before.take())
            .flatten();
        if let Some(before) = &before {
            self.silence_elsewhere(&user, before, id).await;
        }
        let taken = tokio::time::timeout(TAKE_WITHIN, self.hand_over(&user, id, position_ms))
            .await
            .unwrap_or(Err(SonosError::NotNow));
        let Err(error) = taken else {
            return;
        };
        tracing::warn!(?error, "a sonos room did not take its queue");
        // What played there before goes on with nobody to stop it.
        if let Some(before) = &before {
            self.silence(&user, before).await;
        }
        let why = match error {
            SonosError::RoomGone => SonosEnd::RoomGone,
            SonosError::LoginExpired | SonosError::NotLinked => SonosEnd::LoginExpired,
            _ => SonosEnd::Unreachable,
        };
        self.finish(id, why).await;
    }

    /// Pause the queue `before` when the new one plays in another room.
    async fn silence_elsewhere(&self, user: &str, before: &str, now_in: &str) {
        let place = |queue: &str| self.read(queue, |playing, _| playing.queue.group.clone());
        if place(before) != place(now_in) {
            self.silence(user, before).await;
        }
    }

    /// Pause the room of a queue that is over, if it still plays it.
    async fn silence(&self, user: &str, before: &str) {
        if let Ok(Whose::Ours) = self.ask_whose(before).await
            && let Err(error) = self.transport(user, before, Transport::Pause).await
        {
            tracing::info!(?error, "the room that played before was not paused");
        }
    }

    async fn hand_over(&self, user: &str, id: &str, position_ms: i64) -> Result<(), SonosError> {
        let base = self.speaker_base().ok_or(SonosError::NoAddress)?;
        let client = &self.deps().client;
        // The session it may have had ends with the new one, which is no news.
        self.change(id, |playing, _| playing.queue.session = None);
        let session = {
            let start = || {
                let group = self.read(id, |playing, _| playing.queue.group.clone());
                async move {
                    let group = group.ok_or(SonosError::NothingPlaying)?;
                    let group = &group;
                    self.with_token(user, |token| async move {
                        client.create_session(&token, group, APP_ID, id).await
                    })
                    .await
                }
            };
            match start().await {
                Err(SonosError::RoomGone) => {
                    self.find_room(user, id).await?;
                    start().await?
                }
                answer => answer?,
            }
            .session_id
        };
        let load = self
            .change(id, |playing, _| {
                playing.queue.session = Some(session.clone());
                LoadCloudQueue {
                    queue_base_url: format!("{base}/sonos/q/{id}/v2.3/"),
                    http_authorization: authorization(&self.deps().crypto, id),
                    use_http_authorization_for_media: true,
                    item_id: playing.queue.current.to_string(),
                    queue_version: playing.queue.version_name(),
                    position_millis: position_ms,
                    play_on_completion: true,
                }
            })
            .ok_or(SonosError::NothingPlaying)?;
        // Kept before the speaker reads it: a restart must not lose it.
        self.save(user).await?;
        let (load, session) = (&load, &session);
        let (loaded, ()) = tokio::join!(
            self.with_token(user, |token| async move {
                client.load_cloud_queue(&token, session, load).await
            }),
            self.subscribe(id),
        );
        if let Err(error) = loaded {
            // The answer may have got lost on its way back.
            match self.ask_whose(id).await {
                Ok(Whose::Ours) => {}
                _ => return Err(error),
            }
        }
        self.change(id, |playing, now| playing.loaded_at = Some(now));
        let _ = self.look(id).await;
        self.read_volume(user, id).await;
        self.ask(Work::Prepare(id.to_owned()));
        self.tell(id).await;
        Ok(())
    }

    async fn read_volume(&self, user: &str, id: &str) {
        let Some(group) = self.read(id, |playing, _| playing.queue.group.clone()) else {
            return;
        };
        let (client, group) = (&self.deps().client, &group);
        let volume = self
            .with_token(
                user,
                |token| async move { client.volume(&token, group).await },
            )
            .await;
        if let Ok(volume) = volume {
            self.change(id, |playing, _| {
                playing.volume = (!volume.fixed).then_some(volume.volume);
            });
        }
    }

    /// End a queue, write that down and tell everyone.
    pub(super) async fn finish(&self, id: &str, why: SonosEnd) {
        let Some(user) = self.change(id, |playing, now| {
            playing.end(why, now);
            playing.user.clone()
        }) else {
            return;
        };
        if let Err(error) = self.save(&user).await {
            tracing::warn!(?error, "the end of a sonos queue was not kept");
        }
        self.tell(id).await;
    }

    // --- what the room does ---------------------------------------------------

    async fn status(&self, id: &str) -> Result<PlaybackStatus, SonosError> {
        let (user, group) = self
            .read(id, |playing, _| {
                (playing.user.clone(), playing.queue.group.clone())
            })
            .ok_or(SonosError::NothingPlaying)?;
        let (client, group) = (&self.deps().client, &group);
        self.with_token(&user, |token| async move {
            client.playback(&token, group).await
        })
        .await
    }

    async fn ask_whose(&self, id: &str) -> Result<Whose, SonosError> {
        let status = self.status(id).await?;
        Ok(self
            .read(id, |playing, _| whose(&playing.queue, &status))
            .unwrap_or(Whose::Unknown))
    }

    /// Ask a room what it plays and take that over. A queue the room no
    /// longer plays is over. A room grouped anew is looked for first.
    ///
    /// # Errors
    ///
    /// [`SonosError::RoomGone`] once the queue is over for that reason, and
    /// [`SonosError::NotNow`] while Sonos does not say where the room is.
    async fn look(&self, id: &str) -> Result<Whose, SonosError> {
        self.change(id, |playing, now| playing.heard_at = now);
        let status = match self.status(id).await {
            Err(SonosError::RoomGone) => {
                self.follow_room(id).await?;
                self.status(id).await?
            }
            status => status?,
        };
        let found = self
            .read(id, |playing, now| {
                let settled =
                    playing.confirmed || playing.loaded_at.is_some_and(|at| now - at > SETTLE_MS);
                (whose(&playing.queue, &status), settled && !playing.over())
            })
            .unwrap_or((Whose::Unknown, false));
        match found {
            (Whose::Foreign, true) => self.finish(id, SonosEnd::TakenOver).await,
            (Whose::Foreign, false) => {}
            _ => self.take(id, &status).await,
        }
        Ok(found.0)
    }

    /// Look before a command that builds on what the room does, when that
    /// is not known for sure: after a restart, or after a long silence.
    async fn be_sure(&self, id: &str) -> Result<(), SonosError> {
        let sure = self.read(id, |playing, now| {
            playing.sure && now - playing.heard_at < ASK_AFTER_MS
        });
        if sure == Some(false) && self.look(id).await? == Whose::Foreign {
            return Err(SonosError::TakenOver);
        }
        Ok(())
    }

    /// Take what a room says it does, asked or as an event. Someone else's
    /// music is looked at twice before the queue counts as taken over: the
    /// word may be older than our load.
    pub(super) async fn take(&self, id: &str, status: &PlaybackStatus) {
        let outcome = self.change(id, |playing, now| {
            if playing.over() {
                return None;
            }
            match whose(&playing.queue, status) {
                Whose::Foreign => return Some((false, false, true)),
                // Before the first word of our queue, silence says nothing.
                Whose::Unknown if !playing.confirmed => return None,
                Whose::Unknown => {}
                Whose::Ours => playing.confirmed = true,
            }
            playing.sure = true;
            playing.heard_at = now;
            let before = (playing.state, playing.queue.version);
            playing.state = match status.playback_state {
                PlaybackState::Playing => SonosState::Playing,
                PlaybackState::Buffering => SonosState::Buffering,
                PlaybackState::Paused | PlaybackState::Idle => SonosState::Paused,
            };
            if before.0 == SonosState::Playing || playing.plays() {
                playing.played_at = now;
            }
            if playing.plays() {
                playing.failed = false;
            }
            let item = status.item_id.as_deref().and_then(|id| id.parse().ok());
            let moved = item.is_some_and(|item| playing.queue.now_at(item));
            if item.is_some() {
                playing.place(status.position_millis, now);
            }
            Some((moved, playing.queue.version != before.1, false))
        });
        match outcome.flatten() {
            None => {}
            Some((_, _, true)) => {
                self.ask(Work::Look(id.to_owned()));
            }
            Some((moved, edited, false)) => {
                if edited {
                    self.ask(Work::Refresh(id.to_owned()));
                }
                if moved {
                    self.ask(Work::Prepare(id.to_owned()));
                }
                self.tell(id).await;
            }
        }
    }

    /// What `user`'s newest queue does, asking the room when it has been
    /// silent for a while.
    pub(super) async fn current(&self, user: &str) -> Result<Option<SonosPlayback>, SonosError> {
        self.restore().await?;
        let Some(id) = self.latest(user) else {
            return Ok(None);
        };
        let lost = self.read(&id, |playing, now| {
            playing.state == SonosState::Starting && now - playing.started_at > START_WITHIN_MS
        });
        if lost == Some(true) {
            self.finish(&id, SonosEnd::Unreachable).await;
        }
        let silent = self.read(&id, |playing, now| {
            !playing.over() && playing.loaded_at.is_some() && now - playing.heard_at > ASK_AFTER_MS
        });
        if silent == Some(true)
            && let Err(error) = self.look(&id).await
        {
            tracing::info!(?error, "a sonos room was not asked");
        }
        Ok(self.playback(&id).await)
    }

    // --- rooms and events -------------------------------------------------------

    /// Find the room of a queue again after its group is gone, among the
    /// groups that hold one of its speakers: the one that plays the queue,
    /// or, before it plays anywhere, one that is the same room or silent. A
    /// room with other music in it is never taken for it.
    ///
    /// # Errors
    ///
    /// [`SonosError::RoomGone`] when every such group said clearly that it
    /// is not the one, [`SonosError::NothingPlaying`] when one is silent and
    /// may still become it, [`SonosError::NotNow`] when one did not answer.
    async fn find_room(&self, user: &str, id: &str) -> Result<(), SonosError> {
        let (household, players, plays) = self
            .read(id, |playing, _| {
                (
                    playing.queue.household.clone(),
                    playing.queue.players.clone(),
                    playing.loaded_at.is_some(),
                )
            })
            .ok_or(SonosError::NothingPlaying)?;
        let (client, household) = (&self.deps().client, &household);
        let groups = self
            .with_token(user, |token| async move {
                client.groups(&token, household).await
            })
            .await?;
        let (mut silent, mut unclear) = (false, false);
        for group in groups {
            let ours = group.player_ids.iter().filter(|id| players.contains(id));
            let ours = ours.count();
            if ours == 0 {
                continue;
            }
            if plays {
                let place = &group.id;
                let status = self
                    .with_token(
                        user,
                        |token| async move { client.playback(&token, place).await },
                    )
                    .await;
                let whose = status
                    .ok()
                    .and_then(|status| self.read(id, |playing, _| whose(&playing.queue, &status)));
                match whose {
                    Some(Whose::Ours) => {}
                    Some(Whose::Foreign) => continue,
                    Some(Whose::Unknown) => {
                        silent = true;
                        continue;
                    }
                    None => {
                        unclear = true;
                        continue;
                    }
                }
            } else {
                let same = ours == players.len() && ours == group.player_ids.len();
                if !same && group.playback_state == PlaybackState::Playing {
                    continue;
                }
            }
            self.change(id, |playing, _| {
                playing.queue.group = group.id;
                playing.queue.room = group.name;
                playing.queue.players = group.player_ids;
            });
            return Ok(());
        }
        Err(if unclear {
            SonosError::NotNow
        } else if silent {
            SonosError::NothingPlaying
        } else {
            SonosError::RoomGone
        })
    }

    /// Find a playing queue's room again, or end the queue once the room is
    /// clearly gone. While that is unclear the worker goes on looking.
    async fn follow_room(&self, id: &str) -> Result<(), SonosError> {
        let Some((user, false)) =
            self.read(id, |playing, _| (playing.user.clone(), playing.over()))
        else {
            return Err(SonosError::RoomGone);
        };
        match self.find_room(&user, id).await {
            Ok(()) => {
                if let Err(error) = self.save(&user).await {
                    tracing::warn!(?error, "a room's new group was not kept");
                }
                self.ask(Work::Subscribe(id.to_owned()));
                Ok(())
            }
            Err(SonosError::RoomGone) => {
                self.finish(id, SonosEnd::RoomGone).await;
                Err(SonosError::RoomGone)
            }
            Err(error) => {
                tracing::info!(?error, "a sonos room was not found yet");
                self.ask(Work::Regroup(id.to_owned()));
                Err(SonosError::NotNow)
            }
        }
    }

    async fn regroup(&self, id: &str) {
        // One search at a time: each unclear answer asks for another.
        if self.change(id, |playing, _| {
            std::mem::replace(&mut playing.sought, true)
        }) != Some(false)
        {
            return;
        }
        for attempt in 0..REGROUP_TRIES {
            let Some((user, false)) =
                self.read(id, |playing, _| (playing.user.clone(), playing.over()))
            else {
                break;
            };
            match self.find_room(&user, id).await {
                Ok(()) => {
                    if let Err(error) = self.save(&user).await {
                        tracing::warn!(?error, "a room's new group was not kept");
                    }
                    self.subscribe(id).await;
                    self.read_volume(&user, id).await;
                    let _ = self.look(id).await;
                    self.tell(id).await;
                    break;
                }
                Err(SonosError::RoomGone) => {
                    self.finish(id, SonosEnd::RoomGone).await;
                    break;
                }
                // Its speakers joined a silent room and lost the queue.
                Err(SonosError::NothingPlaying) if attempt + 1 == REGROUP_TRIES => {
                    self.finish(id, SonosEnd::RoomGone).await;
                }
                // Speakers take a moment to agree on who leads.
                Err(error) => {
                    tracing::info!(?error, "a sonos room was not found yet");
                    tokio::time::sleep(REGROUP_PAUSE * (attempt + 1)).await;
                }
            }
        }
        self.change(id, |playing, _| playing.sought = false);
    }

    /// Ask for a room's events. Without them the speakers' own reports and
    /// a look now and then still tell what it does.
    async fn subscribe(&self, id: &str) {
        let place = self.change(id, |playing, now| {
            playing.subscribed_at = now;
            playing
                .queue
                .session
                .clone()
                .map(|session| (playing.user.clone(), playing.queue.group.clone(), session))
        });
        let Some(Some((user, group, session))) = place else {
            return;
        };
        let (client, group, session) = (&self.deps().client, &group, &session);
        let asked = self
            .with_token(&user, |token| async move {
                client.subscribe(&token, group, session).await
            })
            .await;
        if let Err(error) = asked {
            tracing::warn!(
                ?error,
                "no sonos events; is the event address registered with the key at Sonos?"
            );
        }
    }

    /// Renew the events of a queue that has played for days.
    pub(super) fn keep_subscribed(&self, id: &str) {
        let due = self.read(id, |playing, now| {
            !playing.over() && now - playing.subscribed_at > SUBSCRIBE_AFTER_MS
        });
        if due == Some(true) {
            self.ask(Work::Subscribe(id.to_owned()));
        }
    }

    async fn refresh(&self, id: &str) {
        let Some((user, Some(session))) = self.read(id, |playing, _| {
            (playing.user.clone(), playing.queue.session.clone())
        }) else {
            return;
        };
        let (client, session) = (&self.deps().client, &session);
        let told = self
            .with_token(&user, |token| async move {
                client.refresh_cloud_queue(&token, session).await
            })
            .await;
        if let Err(error) = told {
            // It asks for the version by itself every few minutes.
            tracing::info!(?error, "a speaker was not told that its queue changed");
        }
    }

    // --- conversion -------------------------------------------------------------

    /// Convert `track` for `user` if the speakers do not take it as it is.
    async fn convert(&self, user: &str, track: &PlayerTrack) {
        if plays_as_is(track) || !self.converts() {
            return;
        }
        let Ok(Some(restricted)) = self.restricted(user).await else {
            return;
        };
        let target = Target::up_to_48k(track.sample_rate, track.bit_depth);
        let whole = &self.deps().whole;
        match whole.open(user, restricted, &track.id, target, true).await {
            Ok(_) | Err(WholeError::Busy | WholeError::NotFound) => {}
            Err(error) => tracing::warn!(%error, track = %track.id, "not converted for sonos"),
        }
    }

    /// An item's owner and track.
    async fn track_of(&self, id: &str, item: Option<u64>) -> Option<(String, PlayerTrack)> {
        let (user, track) = self.read(id, |playing, _| {
            let item = item.unwrap_or(playing.queue.current);
            let track = playing.queue.item(item).map(|item| item.track.clone());
            track.map(|track| (playing.user.clone(), track))
        })??;
        let track = self.deps().library.track(&track).await.ok()??;
        Some((user, track))
    }

    /// Have `item`, or the one playing, ready before the speaker asks.
    async fn make_ready(&self, id: &str, item: Option<u64>) {
        if let Some((user, track)) = self.track_of(id, item).await {
            self.convert(&user, &track).await;
        }
    }

    /// Whether the speaker can have `item` at once.
    async fn is_ready(&self, id: &str, item: u64) -> bool {
        let Some((user, track)) = self.track_of(id, Some(item)).await else {
            return true;
        };
        if plays_as_is(&track) {
            return true;
        }
        let Ok(Some(restricted)) = self.restricted(&user).await else {
            return true;
        };
        let target = Target::up_to_48k(track.sample_rate, track.bit_depth);
        let whole = &self.deps().whole;
        let there = whole
            .open(&user, restricted, &track.id, target, false)
            .await;
        !matches!(there, Err(WholeError::Busy))
    }

    /// Convert the songs that come next.
    async fn prepare(&self, id: &str) {
        let next = self.read(id, |playing, _| {
            let songs = playing.queue.songs().skip(playing.queue.index());
            let tracks: Vec<String> = songs
                .take(1 + AHEAD)
                .map(|item| item.track.clone())
                .collect();
            (playing.user.clone(), tracks)
        });
        let Some((user, ids)) = next else {
            return;
        };
        let Ok(tracks) = self.tracks(&ids).await else {
            return;
        };
        for track in ids.iter().filter_map(|id| tracks.get(id)) {
            self.convert(&user, track).await;
        }
    }

    // --- commands ----------------------------------------------------------------

    async fn transport(&self, user: &str, id: &str, command: Transport) -> Result<(), SonosError> {
        let group = self
            .read(id, |playing, _| playing.queue.group.clone())
            .ok_or(SonosError::NothingPlaying)?;
        let (client, group) = (&self.deps().client, &group);
        self.with_token(user, |token| async move {
            client.transport(&token, group, command).await
        })
        .await
    }

    /// Carry out `command` on what `user` plays.
    pub(super) async fn command(&self, user: &str, command: Command) -> Result<String, SonosError> {
        self.restore().await?;
        let lane = self.lane(user);
        let _lane = lane.lock().await;
        let id = self.active(user)?;
        if self.read(&id, |playing, _| playing.loaded_at.is_none()) == Some(true) {
            // It is still being handed over.
            return Err(SonosError::NotNow);
        }
        let done = self.carry_out(user, &id, command).await;
        if matches!(
            done,
            Err(SonosError::RoomGone | SonosError::NotNow | SonosError::Unreachable(_))
        ) {
            // The room knows best what became of it.
            self.ask(Work::Look(id.clone()));
        }
        done?;
        self.tell(&id).await;
        Ok(id)
    }

    async fn carry_out(&self, user: &str, id: &str, command: Command) -> Result<(), SonosError> {
        let client = &self.deps().client;
        match command {
            Command::Play | Command::Pause => {
                let wanted = match command {
                    Command::Play => Transport::Play,
                    _ => Transport::Pause,
                };
                match self.look(id).await? {
                    Whose::Ours => self.transport(user, id, wanted).await?,
                    Whose::Foreign => return Err(SonosError::TakenOver),
                    // The speaker lost it, as after a power cut. Asked to
                    // play, it is handed the queue again where it stood.
                    Whose::Unknown if command == Command::Play => {
                        let position_ms = self
                            .change(id, |playing, now| {
                                playing.start_anew(now);
                                playing.position_ms
                            })
                            .unwrap_or(0);
                        let taken = self.ask(Work::Start {
                            queue: id.to_owned(),
                            position_ms,
                        });
                        if !taken {
                            self.finish(id, SonosEnd::Unreachable).await;
                            return Err(SonosError::NotNow);
                        }
                        return Ok(());
                    }
                    Whose::Unknown => {}
                }
                self.change(id, |playing, now| {
                    playing.wanted = None;
                    let position = playing.position(now);
                    playing.place(position, now);
                    playing.played_at = now;
                    playing.state = match wanted {
                        Transport::Play => SonosState::Playing,
                        Transport::Pause => SonosState::Paused,
                    };
                });
                Ok(())
            }
            Command::Next | Command::Previous | Command::Jump(_) => {
                self.be_sure(id).await?;
                let target = self
                    .read(id, |playing, now| {
                        let queue = &playing.queue;
                        match command {
                            Command::Next => queue.next().map(|item| item.id),
                            Command::Previous if playing.position(now) > START_OVER_MS => {
                                Some(queue.current)
                            }
                            Command::Previous => {
                                Some(queue.previous().map_or(queue.current, |item| item.id))
                            }
                            Command::Jump(item) => queue
                                .item(item)
                                .filter(|item| !item.deleted)
                                .map(|item| item.id),
                            _ => None,
                        }
                    })
                    .flatten()
                    .ok_or(match command {
                        Command::Next => SonosError::LastSong,
                        _ => SonosError::Stale,
                    })?;
                let play = self.change(id, |playing, _| {
                    playing.wanted = Some(target);
                    playing.state != SonosState::Paused
                });
                let play = play.unwrap_or(true);
                if self.is_ready(id, target).await {
                    return self.skip(user, id, target, play).await;
                }
                // The worker converts it first: a remote that hangs up would
                // throw that work away.
                self.change(id, |playing, now| {
                    let position = playing.position(now);
                    playing.place(position, now);
                    if play {
                        playing.state = SonosState::Buffering;
                    }
                });
                self.ask(Work::Skip {
                    queue: id.to_owned(),
                    item: target,
                    play,
                });
                Ok(())
            }
            Command::Seek(position_ms) => {
                self.be_sure(id).await?;
                let session = self.session(id)?;
                let item = self
                    .read(id, |playing, _| playing.queue.current.to_string())
                    .unwrap_or_default();
                let (session, item) = (&session, &item);
                let position_ms = position_ms.max(0);
                self.with_token(user, |token| async move {
                    client.seek(&token, session, item, position_ms).await
                })
                .await?;
                self.change(id, |playing, now| playing.place(position_ms, now));
                Ok(())
            }
            Command::Volume(volume) => {
                self.be_sure(id).await?;
                let group = self.group(id)?;
                let group = &group;
                self.with_token(user, |token| async move {
                    client.set_volume(&token, group, volume).await
                })
                .await?;
                self.change(id, |playing, _| playing.volume = Some(volume.min(100)));
                Ok(())
            }
            Command::VolumeBy(delta) => {
                self.be_sure(id).await?;
                let group = self.group(id)?;
                let group = &group;
                self.with_token(user, |token| async move {
                    client.change_volume(&token, group, delta).await
                })
                .await?;
                self.change(id, |playing, _| {
                    playing.volume = playing.volume.map(|volume| {
                        let volume = i16::from(volume) + i16::from(delta);
                        u8::try_from(volume.clamp(0, 100)).unwrap_or(0)
                    });
                });
                Ok(())
            }
        }
    }

    /// Go to an item of our own session, which another app's music never is.
    async fn skip(&self, user: &str, id: &str, item: u64, play: bool) -> Result<(), SonosError> {
        let client = &self.deps().client;
        let (session, name) = (&self.session(id)?, &item.to_string());
        self.with_token(user, |token| async move {
            client.skip_to_item(&token, session, name, play).await
        })
        .await?;
        self.change(id, |playing, now| {
            playing.queue.now_at(item);
            playing.place(0, now);
            playing.wanted = None;
        });
        self.ask(Work::Prepare(id.to_owned()));
        Ok(())
    }

    /// Convert the item a skip goes to, then go there, unless something else
    /// was wanted meanwhile.
    async fn skip_once_ready(&self, id: &str, item: u64, play: bool) {
        self.make_ready(id, Some(item)).await;
        let Some(user) = self.read(id, |playing, _| playing.user.clone()) else {
            return;
        };
        let lane = self.lane(&user);
        let _lane = lane.lock().await;
        let still = self.read(id, |playing, _| {
            !playing.over() && playing.wanted == Some(item)
        });
        if still != Some(true) {
            return;
        }
        if let Err(error) = self.skip(&user, id, item, play).await {
            tracing::warn!(?error, "a sonos room did not go to a converted song");
            let _ = self.look(id).await;
        }
        self.tell(id).await;
    }

    fn session(&self, id: &str) -> Result<String, SonosError> {
        self.read(id, |playing, _| playing.queue.session.clone())
            .flatten()
            .ok_or(SonosError::NotNow)
    }

    fn group(&self, id: &str) -> Result<String, SonosError> {
        self.read(id, |playing, _| playing.queue.group.clone())
            .ok_or(SonosError::NothingPlaying)
    }

    /// Change the songs to come of the queue `id`.
    pub(super) async fn edit(
        &self,
        user: &str,
        id: &str,
        edit: Edit,
    ) -> Result<Vec<String>, SonosError> {
        self.restore().await?;
        let (tracks, left_out) = match &edit {
            Edit::Replace { tracks, .. } if tracks.is_empty() => (Vec::new(), Vec::new()),
            Edit::Replace { tracks, .. } | Edit::Add { tracks, .. } => {
                self.sort_out(user, tracks.clone()).await?
            }
        };
        let lane = self.lane(user);
        let _lane = lane.lock().await;
        if self.active(user)? != id {
            return Err(SonosError::Stale);
        }
        // Where the room is decides what "next" means.
        self.be_sure(id).await?;
        self.change(id, |playing, _| {
            let queue = &mut playing.queue;
            match edit {
                Edit::Replace { after, .. } if after != queue.current => {
                    return Err(SonosError::Stale);
                }
                Edit::Replace { .. } => queue.replace_upcoming(tracks),
                Edit::Add { next, .. } => {
                    let ahead = queue.songs().count() - queue.index();
                    if ahead + tracks.len() > MAX_SONGS + 1 {
                        return Err(SonosError::Invalid("The queue holds 1000 songs at most."));
                    }
                    if !tracks.is_empty() {
                        queue.add(tracks, next);
                    }
                }
            }
            Ok(())
        })
        .ok_or(SonosError::NothingPlaying)??;
        self.save(user).await?;
        self.ask(Work::Refresh(id.to_owned()));
        self.ask(Work::Prepare(id.to_owned()));
        self.tell(id).await;
        Ok(left_out)
    }

    /// Stop what `user` plays: pause the room if it still plays the queue,
    /// and end the queue. The answer says where it stood.
    pub(super) async fn stop(&self, user: &str) -> Result<Option<SonosPlayback>, SonosError> {
        self.restore().await?;
        let lane = self.lane(user);
        let _lane = lane.lock().await;
        let id = self.active(user)?;
        let before = self
            .change(&id, |playing, _| playing.before.take())
            .flatten();
        if let Some(before) = before {
            // This one never sounded; what it was to follow still does.
            self.silence(user, &before).await;
        }
        match self.look(&id).await {
            Ok(Whose::Ours) => match self.transport(user, &id, Transport::Pause).await {
                // Paused already, or at the end.
                Ok(()) | Err(SonosError::NotNow) => {}
                Err(error) => return Err(error),
            },
            Ok(_)
            | Err(SonosError::RoomGone | SonosError::LoginExpired | SonosError::NotLinked) => {}
            Err(error) => return Err(error),
        }
        self.finish(&id, SonosEnd::Stopped).await;
        Ok(self.playback(&id).await)
    }
}
