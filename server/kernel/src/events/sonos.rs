//! What a person's Sonos room plays, as their pages and apps show it. The
//! one shape for the state route, every command's answer and the
//! `sonos_changed` event, so whichever came last can be told by `rev`.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::PlayQueueTrack;

/// What the room does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SonosState {
    /// The room is being handed its queue.
    Starting,
    /// It plays.
    Playing,
    /// It loads a song.
    Buffering,
    /// It is paused, or at the end of the queue.
    Paused,
    /// The queue is over; `ended_by` says why.
    Ended,
}

/// Why a queue is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SonosEnd {
    /// The person stopped it.
    Stopped,
    /// The person started something else.
    Replaced,
    /// Another app or person played something in the room.
    TakenOver,
    /// The room is gone: switched off, or grouped away.
    RoomGone,
    /// Sonos no longer accepts the login.
    LoginExpired,
    /// The room did not take the queue.
    Unreachable,
}

/// What a person's Sonos room plays.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SonosPlayback {
    /// The queue; a new one starts with every play.
    pub queue_id: String,
    /// The room's name.
    pub room: String,
    /// The household the room is in.
    pub household_id: String,
    /// The room, as the rooms list names it now.
    pub group_id: String,
    /// What the room does.
    pub state: SonosState,
    /// It has been silent so long that no page or app should still act as
    /// its remote by itself. It goes on where it was when it is told to.
    pub dormant: bool,
    /// Why it ended, once it has.
    pub ended_by: Option<SonosEnd>,
    /// The room could not play the song it is on.
    pub failed: bool,
    /// The queue item playing.
    pub item_id: u64,
    /// Its track; null once it left the library.
    pub track: Option<PlayQueueTrack>,
    /// Its place in the queue, from 0.
    pub index: usize,
    /// How many songs the queue holds.
    pub count: usize,
    /// How far into the song, at `now_ms`. It goes on from there while the
    /// room plays.
    pub position_ms: i64,
    /// This server's clock when the answer was made, unix milliseconds.
    pub now_ms: i64,
    /// The room's volume, 0 to 100; null until known, and where it is fixed.
    pub volume: Option<u8>,
    /// Rises with every edit of the queue.
    pub queue_version: u64,
    /// Rises with every change: of two answers the one with the higher
    /// number is newer.
    pub rev: i64,
}

/// `sonos_changed`: what the person's Sonos room plays changed.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SonosChanged {
    /// What it plays now, or how it ended.
    pub playback: SonosPlayback,
}
