//! A queue as the speakers read it: the songs in order, each under an item
//! id that is never used again, and a version that rises with every edit.
//!
//! The speaker holds a window of the queue and may be a song further than
//! the server knows. So a song taken out stays as a tombstone (`deleted`)
//! the speaker is told about, and if it turns out to play one after all, the
//! song comes back ([`Queue::now_at`]).

use droppedneedle_kernel::events::SonosEnd;
use serde::{Deserialize, Serialize};

/// Most songs to come one queue takes.
pub const MAX_SONGS: usize = 1000;
/// Most tombstones kept: more than a speaker's window holds.
const KEPT_TOMBSTONES: usize = 100;
/// Most songs one side of a window holds, whatever the speaker asks.
const MAX_WINDOW: usize = 50;

/// One song of a queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// Its id, never used again in this queue.
    pub id: u64,
    /// The library track.
    pub track: String,
    /// Taken out since the speaker may have seen it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
}

/// A queue and the room it plays in, as kept across restarts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Queue {
    /// Random id; part of the address the speakers use.
    pub id: String,
    /// The household of the room.
    pub household: String,
    /// The room's group id now.
    pub group: String,
    /// The room's name.
    pub room: String,
    /// The speakers of the room, by which it is found again once grouped
    /// anew.
    pub players: Vec<String>,
    /// This server's session in the room, once there is one.
    pub session: Option<String>,
    /// Rises with every edit.
    pub version: u64,
    /// The next item's id.
    pub next_id: u64,
    /// Every item, tombstones included.
    pub items: Vec<Item>,
    /// The item playing, as far as known.
    pub current: u64,
    /// When it was made, unix milliseconds.
    pub created_at: i64,
    /// Why and when it ended, unix milliseconds.
    pub ended: Option<(SonosEnd, i64)>,
}

/// A stretch of a queue for the speaker.
#[derive(Debug, PartialEq, Eq)]
pub struct Window<'a> {
    /// The items, in order.
    pub items: &'a [Item],
    /// Nothing comes before them.
    pub from_start: bool,
    /// Nothing comes after them.
    pub to_end: bool,
}

impl Queue {
    /// Append `tracks` behind the last item.
    pub fn append(&mut self, tracks: Vec<String>) {
        let at = self.items.len();
        self.insert(at, tracks);
    }

    fn insert(&mut self, at: usize, tracks: Vec<String>) {
        let first = self.next_id;
        self.next_id += tracks.len() as u64;
        let items = tracks.into_iter().zip(first..).map(|(track, id)| Item {
            id,
            track,
            deleted: false,
        });
        self.items.splice(at..at, items);
    }

    /// The version as the speaker sees it: it names the queue too, so what a
    /// room reports can be told from another app's queue.
    #[must_use]
    pub fn version_name(&self) -> String {
        format!("{}{}", self.version_prefix(), self.version)
    }

    fn version_prefix(&self) -> String {
        format!("{}-", self.id.get(..12).unwrap_or(&self.id))
    }

    /// Whether a room that reports `version` plays this queue.
    #[must_use]
    pub fn is_ours(&self, version: Option<&str>) -> bool {
        version.is_some_and(|version| version.starts_with(&self.version_prefix()))
    }

    fn position(&self, id: u64) -> Option<usize> {
        self.items.iter().position(|item| item.id == id)
    }

    /// The item with this id, unless it left long ago.
    #[must_use]
    pub fn item(&self, id: u64) -> Option<&Item> {
        self.position(id).map(|at| &self.items[at])
    }

    /// The item playing.
    #[must_use]
    pub fn playing(&self) -> Option<&Item> {
        self.item(self.current)
    }

    /// The songs still in the queue, in order.
    pub fn songs(&self) -> impl DoubleEndedIterator<Item = &Item> {
        self.items.iter().filter(|item| !item.deleted)
    }

    /// The item playing's place among the songs, from 0.
    #[must_use]
    pub fn index(&self) -> usize {
        self.items
            .iter()
            .take_while(|item| item.id != self.current)
            .filter(|item| !item.deleted)
            .count()
    }

    /// The song after the one playing.
    #[must_use]
    pub fn next(&self) -> Option<&Item> {
        let at = self.position(self.current)?;
        self.items[at + 1..].iter().find(|item| !item.deleted)
    }

    /// The song before the one playing.
    #[must_use]
    pub fn previous(&self) -> Option<&Item> {
        let at = self.position(self.current)?;
        self.items[..at].iter().rev().find(|item| !item.deleted)
    }

    /// The speaker is at `id`. False when this queue has no such item, or
    /// was there already.
    pub fn now_at(&mut self, id: u64) -> bool {
        let Some(at) = self.position(id) else {
            return false;
        };
        let revived = std::mem::take(&mut self.items[at].deleted);
        if revived {
            self.version += 1;
        }
        let moved = self.current != id;
        self.current = id;
        moved || revived
    }

    /// Put `tracks` in place of every song after the one playing.
    pub fn replace_upcoming(&mut self, tracks: Vec<String>) {
        let at = self.position(self.current).map_or(0, |at| at + 1);
        for item in &mut self.items[at..] {
            item.deleted = true;
        }
        self.append(tracks);
        self.edited();
    }

    /// Add `tracks`, right after the song playing or behind the last one.
    pub fn add(&mut self, tracks: Vec<String>, next: bool) {
        if next {
            let at = self
                .position(self.current)
                .map_or(self.items.len(), |at| at + 1);
            self.insert(at, tracks);
        } else {
            self.append(tracks);
        }
        self.edited();
    }

    /// Only the tombstones nearest the song playing stay: those are the ones
    /// the speaker may still move to.
    fn edited(&mut self) {
        self.version += 1;
        let at = self.position(self.current).unwrap_or(0);
        let mut distances: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.deleted)
            .map(|(index, _)| index.abs_diff(at))
            .collect();
        distances.sort_unstable();
        let Some(farthest) = distances.get(KEPT_TOMBSTONES).copied() else {
            return;
        };
        let mut index = 0;
        self.items.retain(|item| {
            let stays = !item.deleted || usize::abs_diff(index, at) < farthest;
            index += 1;
            stays
        });
    }

    /// Up to `before` songs before `id` and `after` songs after it, with the
    /// tombstones between them. An id this queue does not know, or none,
    /// stands for the song playing.
    #[must_use]
    pub fn window(&self, id: Option<u64>, before: usize, after: usize) -> Window<'_> {
        let at = id
            .and_then(|id| self.position(id))
            .or_else(|| self.position(self.current))
            .unwrap_or(0);
        let reach = |wanted: usize, songs: &mut dyn Iterator<Item = &Item>| {
            let mut left = wanted.min(MAX_WINDOW);
            songs
                .take_while(|item| {
                    let fits = item.deleted || left > 0;
                    left -= usize::from(!item.deleted && left > 0);
                    fits
                })
                .count()
        };
        let first = at - reach(before, &mut self.items[..at].iter().rev());
        let behind = self.items.get(at + 1..).unwrap_or_default();
        let last = (at + 1 + reach(after, &mut behind.iter())).min(self.items.len());
        Window {
            items: &self.items[first..last],
            from_start: first == 0,
            to_end: last == self.items.len(),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::sonos) fn queue(tracks: usize) -> Queue {
        let mut queue = Queue {
            id: "0123456789abcdef".to_owned(),
            household: "home".to_owned(),
            group: "g1".to_owned(),
            room: "Kitchen".to_owned(),
            players: vec!["p1".to_owned()],
            session: Some("s1".to_owned()),
            version: 1,
            next_id: 1,
            items: Vec::new(),
            current: 1,
            created_at: 0,
            ended: None,
        };
        queue.append((1..=tracks).map(|n| format!("t{n}")).collect());
        queue
    }

    fn songs(queue: &Queue) -> Vec<&str> {
        queue.songs().map(|item| item.track.as_str()).collect()
    }

    #[test]
    fn a_window_counts_songs_and_carries_the_tombstones_between() {
        let mut queue = queue(30);
        queue.now_at(12);
        let window = queue.window(Some(12), 9, 10);
        assert_eq!(window.items.len(), 20);
        assert_eq!(
            (window.items[0].id, window.items[19].id),
            (3, 22),
            "nine before, the song, ten after"
        );
        assert!(!window.from_start && !window.to_end);

        queue.replace_upcoming(vec!["x".to_owned(), "y".to_owned()]);
        let window = queue.window(None, 0, 1);
        let shown: Vec<(u64, bool)> = window
            .items
            .iter()
            .map(|item| (item.id, item.deleted))
            .collect();
        assert_eq!(shown.first(), Some(&(12, false)));
        assert_eq!(shown.last(), Some(&(31, false)));
        assert_eq!(shown.iter().filter(|(_, deleted)| *deleted).count(), 18);
        assert!(!window.to_end);
        assert!(queue.window(Some(9999), 100, 100).to_end);
    }

    #[test]
    fn the_whole_queue_is_one_window_when_it_fits() {
        let queue = queue(3);
        let window = queue.window(Some(1), 10, 10);
        assert_eq!(window.items.len(), 3);
        assert!(window.from_start && window.to_end);
        let empty = Queue {
            items: Vec::new(),
            ..queue
        };
        assert!(empty.window(None, 10, 10).items.is_empty());
    }

    #[test]
    fn edits_keep_the_song_playing_and_never_reuse_an_id() {
        let mut queue = queue(4);
        queue.now_at(2);
        queue.add(vec!["n".to_owned()], true);
        assert_eq!(songs(&queue), ["t1", "t2", "n", "t3", "t4"]);
        queue.add(vec!["e".to_owned()], false);
        queue.replace_upcoming(vec!["z".to_owned()]);
        assert_eq!(songs(&queue), ["t1", "t2", "z"]);
        assert_eq!(queue.version, 4);
        assert_eq!(queue.next().map(|item| item.id), Some(7));
        assert_eq!(queue.previous().map(|item| item.id), Some(1));
        assert_eq!(queue.index(), 1);
    }

    /// The speaker moved on before it heard that the song left.
    #[test]
    fn a_song_taken_out_too_late_comes_back() {
        let mut queue = queue(3);
        queue.replace_upcoming(vec!["z".to_owned()]);
        assert!(queue.now_at(2));
        assert_eq!(songs(&queue), ["t1", "t2", "z"]);
        assert_eq!(queue.version, 3);
        assert!(!queue.now_at(2), "nothing new");
        assert!(!queue.now_at(99), "not an item of this queue");
    }

    /// The speaker has loaded the next song already, so its tombstone stays
    /// whatever else goes.
    #[test]
    fn the_tombstones_next_to_the_song_playing_stay() {
        let mut queue = queue(400);
        queue.replace_upcoming((0..400).map(|n| format!("u{n}")).collect());
        queue.replace_upcoming(vec!["last".to_owned()]);
        let tombstones: Vec<u64> = queue
            .items
            .iter()
            .filter(|item| item.deleted)
            .map(|item| item.id)
            .collect();
        assert_eq!(tombstones.len(), KEPT_TOMBSTONES);
        assert_eq!(tombstones[0], 2);
        assert_eq!(songs(&queue), ["t1", "last"]);
        assert!(queue.now_at(2));
        assert_eq!(songs(&queue), ["t1", "t2", "last"]);
    }

    #[test]
    fn another_apps_queue_is_not_ours() {
        let queue = queue(1);
        assert!(queue.is_ours(Some("0123456789ab-1")));
        assert!(queue.is_ours(Some("0123456789ab-7")), "an older version");
        assert!(!queue.is_ours(Some("fd6ea96a")));
        assert!(!queue.is_ours(None));
    }
}
