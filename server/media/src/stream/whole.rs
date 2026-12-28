//! Library tracks as whole converted files, for players that take neither
//! the original nor a live transcode: they ask for a length and byte ranges,
//! which only a finished file has.
//!
//! A track is converted once into a FLAC file in the temp folder, at the
//! highest rate such players take, and kept there until newer ones need the
//! room ([`KEPT_BYTES`]). A conversion takes a slot on the same gate as every
//! transcode, so it never adds load of its own, and two callers after the
//! same track wait for one conversion. What an earlier run of the same server
//! left is removed at boot; another server's files in that folder stay.
//!
//! The playback rule is the caller's: [`WholeFiles::open`] checks it for a
//! restricted person exactly as a stream does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use droppedneedle_kernel::clock::Clock;
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use super::engine::{MediaBody, StreamMedia};
use super::framing::file_etag;
use super::leases::TranscodeGate;
use super::local_files::{LibraryFiles, LocateError, RestrictedTrack};
use super::transcode::INPUT;

/// Room the converted files may take together. The temp folder is often
/// small, and a five-minute song in 24 bit takes about 90 MB.
pub const KEPT_BYTES: u64 = 512 * 1024 * 1024;
/// Longest conversion waited for.
const CONVERT_WITHIN: Duration = Duration::from_secs(120);
/// How the names of the files begin; the server's own mark follows.
const PREFIX: &str = "dn-whole-";

/// Why a whole file could not be had.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WholeError {
    /// No such track, or the caller may not play it.
    #[error("no such track")]
    NotFound,
    /// Every conversion slot is taken; ask again in a moment.
    #[error("every conversion slot is taken")]
    Busy,
    /// There is no ffmpeg.
    #[error("no ffmpeg")]
    Unavailable,
    /// The conversion or a read failed. Text for the log only.
    #[error("{0}")]
    Failed(String),
}

/// What the converted file may hold at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// Sample rate in Hz.
    pub sample_rate: i64,
    /// Whether the source is worth 24 bits.
    pub deep: bool,
}

impl Target {
    /// The best a player limited to 48 kHz gets from a source: its own rate
    /// when that is low enough, else the one that divides it evenly.
    #[must_use]
    pub fn up_to_48k(sample_rate: Option<i64>, bit_depth: Option<i64>) -> Self {
        let source = sample_rate.unwrap_or(48_000);
        let rate = match source {
            1..=48_000 => source,
            _ if source % 44_100 == 0 => 44_100,
            _ => 48_000,
        };
        Self {
            sample_rate: rate,
            deep: bit_depth.is_some_and(|depth| depth > 16),
        }
    }
}

/// Converts and keeps whole files. Cheap to clone.
#[derive(Clone)]
pub struct WholeFiles {
    library: LibraryFiles,
    ffmpeg: Option<PathBuf>,
    gate: Arc<TranscodeGate>,
    dir: PathBuf,
    /// How this server's files begin.
    prefix: String,
    clock: Arc<dyn Clock>,
    tracks: Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
}

impl WholeFiles {
    /// Files of `library`, converted by `ffmpeg` on `gate` and kept in
    /// `dir`. Removes what an earlier run left there. `database` tells this
    /// server's files from another's: the temp folder may be shared.
    #[must_use]
    pub fn new(
        library: LibraryFiles,
        ffmpeg: Option<PathBuf>,
        gate: Arc<TranscodeGate>,
        dir: PathBuf,
        database: &Path,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let mark = Sha256::digest(database.as_os_str().as_encoded_bytes());
        let mark: String = mark[..6].iter().map(|b| format!("{b:02x}")).collect();
        let prefix = format!("{PREFIX}{mark}-");
        for (path, _, _) in kept(&dir, &prefix) {
            let _ = std::fs::remove_file(path);
        }
        Self {
            library,
            ffmpeg,
            gate,
            dir,
            prefix,
            clock,
            tracks: Arc::default(),
        }
    }

    /// Whether anything can be converted.
    #[must_use]
    pub fn available(&self) -> bool {
        self.ffmpeg.is_some()
    }

    /// The tracks among `ids` that `user_id` may play while their library is
    /// restricted.
    ///
    /// # Errors
    ///
    /// The read's failure, as text for the log.
    pub async fn may_play(
        &self,
        user_id: &str,
        ids: &[String],
    ) -> Result<std::collections::HashSet<String>, String> {
        self.library
            .may_play(user_id, ids)
            .await
            .map_err(|error| error.to_string())
    }

    /// The converted file of `track_id` for `user_id`. One that is not there
    /// is converted first with `convert`, else it is [`WholeError::Busy`]: a
    /// conversion ends with the call that asked for it, so a request the
    /// player may drop leaves it to someone who stays.
    ///
    /// # Errors
    ///
    /// See [`WholeError`].
    pub async fn open(
        &self,
        user_id: &str,
        restricted: bool,
        track_id: &str,
        target: Target,
        convert: bool,
    ) -> Result<StreamMedia, WholeError> {
        if restricted {
            match self.library.track_for_restricted(user_id, track_id).await {
                Ok(RestrictedTrack::Allowed(_)) => {}
                Ok(RestrictedTrack::Refused | RestrictedTrack::NotFound) => {
                    return Err(WholeError::NotFound);
                }
                Err(error) => return Err(WholeError::Failed(error.to_string())),
            }
        }
        let source = self
            .library
            .locate_track(track_id)
            .await
            .map_err(|error| match error {
                LocateError::Unknown | LocateError::Refused(_) => WholeError::NotFound,
                LocateError::Internal(cause) => WholeError::Failed(cause),
            })?;
        // The source's own tag is part of the name, so a replaced file is
        // converted anew.
        let tag: String = file_etag(&source.metadata)
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        let id: String = track_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let path = self.dir.join(format!(
            "{}{id}-{tag}-{}.flac",
            self.prefix, target.sample_rate
        ));
        if !convert && !path.is_file() {
            return Err(WholeError::Busy);
        }
        let turn = self.turn(track_id);
        let _turn = turn.lock().await;
        if !path.is_file() {
            self.convert(user_id, source.file, &path, target).await?;
            make_room(&self.dir, &self.prefix, &path);
        }
        let opened = std::fs::File::open(&path)
            .and_then(|file| {
                // Read last, thrown out last.
                let _ = file.set_modified(self.clock.now_system());
                file.metadata().map(|metadata| (file, metadata))
            })
            .map_err(|error| WholeError::Failed(error.kind().to_string()))?;
        let (file, metadata) = opened;
        Ok(StreamMedia {
            content_type: "audio/flac".to_owned(),
            total_len: metadata.len(),
            transcoded: false,
            estimated_len: None,
            etag: Some(file_etag(&metadata)),
            body: MediaBody::OpenFile(file),
            lease: None,
        })
    }

    /// One conversion of a track at a time. A track nobody waits for leaves
    /// the table.
    fn turn(&self, track_id: &str) -> Arc<AsyncMutex<()>> {
        let mut tracks = self
            .tracks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tracks.retain(|_, turn| Arc::strong_count(turn) > 1);
        Arc::clone(tracks.entry(track_id.to_owned()).or_default())
    }

    async fn convert(
        &self,
        user_id: &str,
        source: std::fs::File,
        path: &Path,
        target: Target,
    ) -> Result<(), WholeError> {
        let Some(ffmpeg) = &self.ffmpeg else {
            return Err(WholeError::Unavailable);
        };
        let _slot = self
            .gate
            .acquire_owned(user_id)
            .await
            .map_err(|_| WholeError::Busy)?;
        let partial = path.with_extension("part");
        let child = tokio::process::Command::new(ffmpeg)
            .args(arguments(target))
            .arg(&partial)
            .stdin(std::process::Stdio::from(source))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .status();
        let ended = tokio::time::timeout(CONVERT_WITHIN, child).await;
        let done = matches!(&ended, Ok(Ok(status)) if status.success());
        if done && std::fs::rename(&partial, path).is_ok() {
            return Ok(());
        }
        let _ = std::fs::remove_file(&partial);
        Err(WholeError::Failed(match ended {
            Ok(Ok(status)) => format!("ffmpeg ended with {:?}", status.code()),
            Ok(Err(error)) => error.kind().to_string(),
            Err(_) => "the conversion took too long".to_owned(),
        }))
    }
}

/// ffmpeg's arguments up to the output file. A block is 4096 samples: the
/// players this is for want small ones.
fn arguments(target: Target) -> Vec<String> {
    let rate = target.sample_rate.to_string();
    let mut arguments: Vec<&str> = vec![
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-i",
        INPUT,
        "-vn",
        "-map",
        "0:a:0",
        "-ac",
        "2",
        "-ar",
        &rate,
        "-c:a",
        "flac",
        "-frame_size",
        "4096",
        "-sample_fmt",
    ];
    if target.deep {
        arguments.extend(["s32", "-bits_per_raw_sample", "24"]);
    } else {
        arguments.push("s16");
    }
    arguments.extend(["-f", "flac"]);
    arguments.into_iter().map(str::to_owned).collect()
}

/// This server's converted files in `dir`, with their size and when they were last
/// opened.
fn kept(dir: &Path, prefix: &str) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(prefix))
        })
        .filter_map(|entry| {
            let metadata = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            Some((entry.path(), metadata.len(), metadata.modified().ok()?))
        })
        .collect()
}

/// Remove the files unused the longest until the rest fits, never `newest`.
/// One being read stays readable until its reader is done.
fn make_room(dir: &Path, prefix: &str, newest: &Path) {
    let mut files = kept(dir, prefix);
    files.sort_by_key(|(_, _, used)| *used);
    let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
    for (path, size, _) in files {
        if total <= KEPT_BYTES {
            return;
        }
        if path != newest && std::fs::remove_file(&path).is_ok() {
            total -= size;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_stays_or_halves_evenly_down_to_48k() {
        let rate = |source| Target::up_to_48k(Some(source), Some(24)).sample_rate;
        assert_eq!(rate(44_100), 44_100);
        assert_eq!(rate(48_000), 48_000);
        assert_eq!(rate(88_200), 44_100);
        assert_eq!(rate(96_000), 48_000);
        assert_eq!(rate(192_000), 48_000);
        assert_eq!(rate(2_822_400), 44_100);
        assert_eq!(Target::up_to_48k(None, None).sample_rate, 48_000);
        assert!(!Target::up_to_48k(Some(48_000), None).deep);
    }

    #[test]
    fn the_files_unused_the_longest_make_room() {
        let dir = droppedneedle_kernel::test_support::ScratchDir::new("whole-files").unwrap();
        let start = std::time::SystemTime::now() - Duration::from_secs(100);
        for (index, name) in ["a", "b", "c"].iter().enumerate() {
            let file = std::fs::File::create(dir.path().join(format!("{PREFIX}{name}"))).unwrap();
            file.set_len(KEPT_BYTES / 2).unwrap();
            file.set_modified(start + Duration::from_secs(index as u64))
                .unwrap();
        }
        std::fs::write(dir.path().join("another"), b"x").unwrap();
        make_room(dir.path(), PREFIX, &dir.path().join(format!("{PREFIX}c")));
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "another".to_owned(),
                format!("{PREFIX}b"),
                format!("{PREFIX}c")
            ]
        );
    }
}
