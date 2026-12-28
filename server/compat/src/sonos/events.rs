//! What Sonos sends by itself: a room plays, pauses, moves on, is turned up,
//! is grouped anew, or is taken by another app.
//!
//! Every event is signed with this server's key and secret; one that is not
//! is refused before anything is read. A signed one is answered at once and
//! the work it causes is left to the worker: Sonos gives up on an event
//! after a few slow answers.

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use droppedneedle_auth::session::tokens::secret_eq;
use droppedneedle_kernel::events::SonosEnd;
use droppedneedle_providers::sonos::models::{PlaybackStatus, Volume};

use super::speaker::MAX_BODY_BYTES;
use super::{Sonos, Work};

/// The parts of an event its signature covers, in that order.
const SIGNED: [&str; 5] = [
    "x-sonos-event-seq-id",
    "x-sonos-namespace",
    "x-sonos-type",
    "x-sonos-target-type",
    "x-sonos-target-value",
];
const SIGNATURE: &str = "x-sonos-event-signature";
/// The app that holds a room lost it to another.
const EVICTED: &str = "ERROR_SESSION_EVICTED";

/// One event's envelope.
struct Envelope<'a> {
    number: i64,
    kind: &'a str,
    target_kind: &'a str,
    target: &'a str,
}

fn part<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

/// The event's envelope when its signature holds.
fn opened<'a>(headers: &'a HeaderMap, key: &str, secret: &str) -> Option<Envelope<'a>> {
    let mut hash = Sha256::new();
    for name in SIGNED {
        hash.update(part(headers, name));
    }
    hash.update(key);
    hash.update(secret);
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash.finalize());
    if secret.is_empty() || !secret_eq(&signature, part(headers, SIGNATURE)) {
        return None;
    }
    let [number, _, kind, target_kind, target] = SIGNED.map(|name| part(headers, name));
    Some(Envelope {
        number: number.parse().unwrap_or(0),
        kind,
        target_kind,
        target,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionError {
    #[serde(default)]
    error_code: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CoordinatorChanged {
    #[serde(default)]
    group_status: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaybackFailed {
    #[serde(default)]
    error_code: String,
    #[serde(default)]
    reason: String,
}

/// `POST /sonos/events`.
pub(super) async fn receive(State(sonos): State<Sonos>, request: Request) -> StatusCode {
    let Ok(section) = sonos.section() else {
        return StatusCode::NOT_FOUND;
    };
    let (parts, body) = request.into_parts();
    let secret = section.client_secret.expose();
    let Some(envelope) = opened(&parts.headers, &section.client_id, secret) else {
        return StatusCode::NOT_FOUND;
    };
    let Ok(body) = to_bytes(body, MAX_BODY_BYTES).await else {
        return StatusCode::PAYLOAD_TOO_LARGE;
    };
    if let Err(error) = sonos.restore().await {
        tracing::warn!(?error, "a sonos event came before the queues were read");
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    for queue in sonos.concerned(&envelope) {
        sonos.happened(&queue, envelope.kind, &body).await;
    }
    StatusCode::OK
}

impl Sonos {
    /// The queues an event is about, leaving out those that have heard a
    /// newer one of its kind.
    fn concerned(&self, envelope: &Envelope<'_>) -> Vec<String> {
        let session = envelope
            .target_kind
            .to_ascii_lowercase()
            .contains("session");
        self.queues()
            .values_mut()
            .filter(|playing| {
                !playing.over()
                    && if session {
                        playing.queue.session.as_deref() == Some(envelope.target)
                    } else {
                        playing.queue.group == envelope.target
                    }
            })
            .filter_map(|playing| {
                let kind = format!("{}/{}", envelope.kind, envelope.target);
                let newest = playing.seen.entry(kind).or_insert(0);
                let newer = envelope.number >= *newest;
                *newest = envelope.number.max(*newest);
                newer.then(|| playing.queue.id.clone())
            })
            .collect()
    }

    async fn happened(&self, id: &str, kind: &str, body: &[u8]) {
        match kind {
            "playbackStatus" => {
                if let Ok(status) = serde_json::from_slice::<PlaybackStatus>(body) {
                    self.take(id, &status).await;
                }
            }
            "groupVolume" => {
                if let Ok(volume) = serde_json::from_slice::<Volume>(body) {
                    let volume = (!volume.fixed).then_some(volume.volume);
                    let changed = self.change(id, |playing, _| {
                        std::mem::replace(&mut playing.volume, volume) != volume
                    });
                    if changed == Some(true) {
                        self.tell(id).await;
                    }
                }
            }
            "sessionError" => {
                let evicted = serde_json::from_slice::<SessionError>(body)
                    .is_ok_and(|error| error.error_code == EVICTED);
                if evicted {
                    self.finish(id, SonosEnd::TakenOver).await;
                } else {
                    self.ask(Work::Look(id.to_owned()));
                }
            }
            "groupCoordinatorChanged" => {
                let moved = serde_json::from_slice::<CoordinatorChanged>(body)
                    .is_ok_and(|change| change.group_status != "GROUP_STATUS_UPDATED");
                if moved {
                    self.ask(Work::Regroup(id.to_owned()));
                }
            }
            "playbackError" => {
                if let Ok(failed) = serde_json::from_slice::<PlaybackFailed>(body) {
                    tracing::warn!(
                        code = %failed.error_code,
                        reason = %failed.reason,
                        "a sonos room had trouble playing"
                    );
                    self.change(id, |playing, _| playing.failed = true);
                    self.tell(id).await;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in SIGNED.iter().zip([
            "1798453087839",
            "playback",
            "playbackStatus",
            "groupId",
            "RINCON_1:2",
        ]) {
            headers.insert(*name, value.parse().unwrap());
        }
        // sha256 of the five values, then "key" and "secret".
        headers.insert(
            SIGNATURE,
            "VR7OQc8cc1Tri5cgUxUzMS-a4RMD7Ej85moXSoLKKa4"
                .parse()
                .unwrap(),
        );
        headers
    }

    #[test]
    fn an_event_opens_only_with_its_own_signature() {
        let mut headers = event();
        let envelope = opened(&headers, "key", "secret").expect("signed");
        assert_eq!(envelope.number, 1_798_453_087_839);
        assert_eq!(
            (envelope.kind, envelope.target),
            ("playbackStatus", "RINCON_1:2")
        );
        assert!(opened(&headers, "key", "other").is_none());
        assert!(opened(&headers, "key", "").is_none());
        headers.insert("x-sonos-target-value", "RINCON_9:9".parse().unwrap());
        assert!(opened(&headers, "key", "secret").is_none());
    }
}
