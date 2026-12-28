//! A person's Sonos login: the sign-in at Sonos, the tokens it gave, and
//! keeping them fresh.
//!
//! The tokens sit sealed in the person's `user_connections` row `sonos`.
//! Access tokens last a day; one near its end is refreshed before use, by
//! one caller at a time. A login Sonos no longer accepts stays as a row with
//! no tokens, so the person is told to connect again instead of finding
//! Sonos gone.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::{OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use droppedneedle_auth::session::tokens::mint_token;
use droppedneedle_kernel::db::DbError;
use droppedneedle_kernel::events::SonosEnd;
use droppedneedle_providers::ProviderError;
use droppedneedle_providers::sonos::{AppKey, TokenGrant};

use super::{Sonos, SonosError};

/// The `user_connections` service of the login.
const SERVICE: &str = "sonos";
/// How long a started sign-in may take.
const SIGN_IN_WITHIN_MS: i64 = 10 * 60 * 1000;
/// Most sign-ins under way at once.
const MAX_SIGN_INS: usize = 1000;
/// A token this near its end is refreshed first.
const FRESH_FOR_MS: i64 = 5 * 60 * 1000;

/// Sign-ins under way, and who refreshes now.
#[derive(Default)]
pub(super) struct Logins {
    pending: Mutex<HashMap<String, SignIn>>,
    refreshing: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

/// One started sign-in: whose, and the return address sent along, which the
/// token grant has to repeat.
struct SignIn {
    user: String,
    redirect_uri: String,
    until: i64,
}

/// The tokens. Debug is left out on purpose.
#[derive(Clone, Serialize, Deserialize)]
struct Login {
    access_token: String,
    refresh_token: String,
    /// Unix milliseconds.
    expires_at: i64,
}

/// Whether a person has a login.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SonosLogin {
    /// None.
    None,
    /// One that works, as far as known.
    Linked,
    /// One Sonos no longer accepts: connect again.
    Expired,
}

/// How a sign-in ended, as the profile page is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SignInEnd {
    Connected,
    /// Unknown, used or too old.
    State,
    /// Turned down, or Sonos gave no tokens.
    Refused,
}

impl Sonos {
    /// Start a sign-in for `user`, coming back to `redirect_uri`. Answers
    /// the page to open.
    pub(super) fn sign_in(&self, user: &str, redirect_uri: String) -> Result<String, SonosError> {
        let section = self.section()?;
        let state = mint_token().map_err(|error| SonosError::Internal(error.to_string()))?;
        let page = self
            .deps()
            .client
            .authorize_url(&section.client_id, &redirect_uri, &state)
            .ok_or_else(|| SonosError::Internal("no Sonos login address".to_owned()))?;
        let now = self.now();
        let mut pending = self
            .0
            .logins
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // One sign-in per person: a second click replaces the first.
        pending.retain(|_, sign_in| sign_in.until > now && sign_in.user != user);
        if pending.len() >= MAX_SIGN_INS {
            return Err(SonosError::NotNow);
        }
        pending.insert(
            state,
            SignIn {
                user: user.to_owned(),
                redirect_uri,
                until: now + SIGN_IN_WITHIN_MS,
            },
        );
        Ok(page.into())
    }

    /// Finish the sign-in `state` with Sonos' `code`. A state works once.
    pub(super) async fn signed_in(&self, state: &str, code: Option<&str>) -> SignInEnd {
        let sign_in = self
            .0
            .logins
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(state)
            .filter(|sign_in| sign_in.until > self.now());
        let Some(sign_in) = sign_in else {
            return SignInEnd::State;
        };
        let (Some(code), Ok(section)) = (code, self.section()) else {
            return SignInEnd::Refused;
        };
        let key = AppKey {
            id: &section.client_id,
            secret: section.client_secret.expose(),
        };
        let grant = self
            .deps()
            .client
            .exchange_code(key, code, &sign_in.redirect_uri)
            .await;
        let grant = match grant {
            Ok(grant) => grant,
            Err(error) => {
                tracing::warn!(%error, "sonos sign-in got no tokens");
                return SignInEnd::Refused;
            }
        };
        let login = self.login_of(grant, String::new());
        // After a refresh under way, which would put the old login back.
        let turn = Self::turn(&self.0.logins.refreshing, &sign_in.user);
        let _turn = turn.lock().await;
        let saved = match self.seal(&login) {
            Ok(sealed) => self
                .0
                .rows
                .save_enabled(&sign_in.user, SERVICE, &sealed)
                .await
                .map_err(|error| error.to_string()),
            Err(error) => Err(error),
        };
        match saved {
            Ok(()) => SignInEnd::Connected,
            Err(error) => {
                tracing::error!(%error, "sonos login not stored");
                SignInEnd::Refused
            }
        }
    }

    fn login_of(&self, grant: TokenGrant, old_refresh_token: String) -> Login {
        Login {
            access_token: grant.access_token,
            refresh_token: grant.refresh_token.unwrap_or(old_refresh_token),
            expires_at: self.now() + grant.expires_in_secs.max(0) * 1000,
        }
    }

    fn seal(&self, login: &Login) -> Result<String, String> {
        let plain = serde_json::to_string(login).map_err(|error| error.to_string())?;
        self.deps()
            .crypto
            .encrypt(&plain)
            .map_err(|error| error.to_string())
    }

    async fn login_row(&self, user: &str) -> Result<Option<Login>, SonosError> {
        let id = user.to_owned();
        let sealed: Option<String> = self
            .deps()
            .db
            .read("compat.sonos.link", move |conn| {
                conn.query_row(crate::sql::SONOS_LINK.text(), params![id], |row| row.get(0))
                    .optional()
                    .map_err(DbError::from)
            })
            .await
            .map_err(|error| SonosError::Internal(error.to_string()))?;
        // A row that no longer opens (a new data key) reads as expired.
        Ok(sealed.map(|sealed| {
            self.deps()
                .crypto
                .decrypt(&sealed)
                .ok()
                .and_then(|plain| serde_json::from_str(&plain).ok())
                .unwrap_or(Login {
                    access_token: String::new(),
                    refresh_token: String::new(),
                    expires_at: 0,
                })
        }))
    }

    /// Whether `user` has a login.
    pub(super) async fn login(&self, user: &str) -> Result<SonosLogin, SonosError> {
        Ok(match self.login_row(user).await? {
            None => SonosLogin::None,
            Some(login) if login.refresh_token.is_empty() => SonosLogin::Expired,
            Some(_) => SonosLogin::Linked,
        })
    }

    /// A token that works for a while. `refused` is one Sonos just turned
    /// down, which is refreshed whatever its age.
    async fn token(&self, user: &str, refused: Option<&str>) -> Result<String, SonosError> {
        let turn = Self::turn(&self.0.logins.refreshing, user);
        let _turn = turn.lock().await;
        let login = self.login_row(user).await?.ok_or(SonosError::NotLinked)?;
        if login.refresh_token.is_empty() {
            return Err(SonosError::LoginExpired);
        }
        let fresh = login.expires_at - self.now() > FRESH_FOR_MS;
        if fresh && refused != Some(login.access_token.as_str()) {
            return Ok(login.access_token);
        }
        let section = self.section()?;
        let key = AppKey {
            id: &section.client_id,
            secret: section.client_secret.expose(),
        };
        let (login, answer) = match self.deps().client.refresh(key, &login.refresh_token).await {
            Ok(grant) => {
                let login = self.login_of(grant, login.refresh_token);
                let token = login.access_token.clone();
                (login, Ok(token))
            }
            Err(ProviderError::Unauthorized { .. }) => {
                tracing::info!("sonos no longer accepts a login; it has to be connected again");
                let gone = Login {
                    access_token: String::new(),
                    refresh_token: String::new(),
                    expires_at: 0,
                };
                (gone, Err(SonosError::LoginExpired))
            }
            Err(error) => return Err(error.into()),
        };
        // Only while the login is still there: unlinking wins.
        let sealed = self.seal(&login).map_err(SonosError::Internal)?;
        self.0
            .rows
            .replace_if_present(user, SERVICE, &sealed)
            .await
            .map_err(|error| SonosError::Internal(error.to_string()))?;
        answer
    }

    /// Run `call` with `user`'s token, once more with a new one when Sonos
    /// turns the first down.
    pub(super) async fn with_token<T, F, Fut>(&self, user: &str, call: F) -> Result<T, SonosError>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T, ProviderError>>,
    {
        let token = self.token(user, None).await?;
        match call(token.clone()).await {
            Err(ProviderError::Unauthorized { .. }) => {
                let token = self.token(user, Some(&token)).await?;
                call(token).await.map_err(|error| match error {
                    ProviderError::Unauthorized { .. } => SonosError::LoginExpired,
                    error => error.into(),
                })
            }
            answer => answer.map_err(SonosError::from),
        }
    }

    /// Forget `user`'s login. What plays through it is stopped first, as far
    /// as the room still listens.
    pub(super) async fn unlink(&self, user: &str) -> Result<(), SonosError> {
        self.restore().await?;
        if let Ok(queue) = self.active(user) {
            let _ = self.stop(user).await;
            self.finish(&queue, SonosEnd::Stopped).await;
        }
        self.0
            .rows
            .delete(user, SERVICE)
            .await
            .map(|_| ())
            .map_err(|error| SonosError::Internal(error.to_string()))
    }
}
