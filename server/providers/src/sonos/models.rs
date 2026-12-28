//! What Sonos answers, as far as it is read.

use serde::Deserialize;

/// A token grant.
#[derive(Deserialize)]
pub(super) struct TokenAnswer {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
}

/// A refused token grant (RFC 6749 section 5.2).
#[derive(Deserialize)]
pub(super) struct TokenRefusal {
    pub error: String,
}

/// Every household of a login.
#[derive(Deserialize)]
pub(super) struct HouseholdList {
    #[serde(default)]
    pub households: Vec<Household>,
}

/// One household: the speakers of one home.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Household {
    /// Its id.
    pub id: String,
}

/// The rooms of a household.
#[derive(Deserialize)]
pub(super) struct GroupList {
    #[serde(default)]
    pub groups: Vec<Group>,
}

/// Rooms playing together, or one room alone. Its id changes when rooms are
/// grouped anew; the coordinator says which one it was.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    /// Its id, good until the rooms are grouped anew.
    pub id: String,
    /// The name people know, such as `Kitchen + 1`.
    pub name: String,
    /// The speaker that leads the group.
    #[serde(default)]
    pub coordinator_id: String,
    /// What it does now.
    #[serde(default)]
    pub playback_state: PlaybackState,
    /// The speakers in it.
    #[serde(default)]
    pub player_ids: Vec<String>,
}

/// Whether a room plays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum PlaybackState {
    /// Music plays.
    #[serde(rename = "PLAYBACK_STATE_PLAYING")]
    Playing,
    /// Paused, or at the end of its queue.
    #[serde(rename = "PLAYBACK_STATE_PAUSED")]
    Paused,
    /// Loading.
    #[serde(rename = "PLAYBACK_STATE_BUFFERING")]
    Buffering,
    /// Nothing loaded, or a state newer than this server.
    #[default]
    #[serde(rename = "PLAYBACK_STATE_IDLE", other)]
    Idle,
}

/// A room's playback, asked for or sent as an event.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlaybackStatus {
    /// What it does.
    pub playback_state: PlaybackState,
    /// The version of the queue it plays, as the queue's server named it.
    pub queue_version: Option<String>,
    /// The item it plays.
    pub item_id: Option<String>,
    /// Where in it.
    pub position_millis: i64,
}

/// A room's volume, asked for or sent as an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Volume {
    /// 0 to 100.
    pub volume: u8,
    /// Whether it is muted.
    #[serde(default)]
    pub muted: bool,
    /// Whether the room cannot change it, such as a line-level output.
    #[serde(default)]
    pub fixed: bool,
}

/// A session: this app's hold on a room.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    /// Its id.
    pub session_id: String,
}
