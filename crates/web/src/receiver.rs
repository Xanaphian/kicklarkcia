//! The server's side of the receiver: its token and the list of clips it may fetch.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use blake2::{Blake2s256, Digest};
use kicklarkcia_core::receiver::{ReceiverClip, ReceiverList};
use kicklarkcia_core::RecordingStatus;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::{json_no_store, map_core_error};
use crate::remote::{now_sec, random_token};
use crate::security::{json_error, single_header};
use crate::AppState;

const TOKEN_FILE: &str = "alici-anahtar.json";

#[derive(Clone, Serialize, Deserialize)]
struct StoredToken {
    hash: String,
    created_at: i64,
}

struct Inner {
    token: Option<StoredToken>,
    last_seen: Option<i64>,
}

/// Holds only a hash: the token is random, so it needs no slow password hash.
pub struct ReceiverAccess {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl ReceiverAccess {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(TOKEN_FILE);
        let token = std::fs::read(&path)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok());
        Self {
            path,
            inner: Mutex::new(Inner {
                token,
                last_seen: None,
            }),
        }
    }

    /// Makes a new token; an older one stops working.
    fn create(&self) -> Option<String> {
        let token = random_token()?;
        let stored = StoredToken {
            hash: hash(&token),
            created_at: now_sec(),
        };
        let mut inner = self.inner.lock().ok()?;
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&stored).ok()?).ok()?;
        std::fs::rename(&tmp, &self.path).ok()?;
        *inner = Inner {
            token: Some(stored),
            last_seen: None,
        };
        Some(token)
    }

    fn revoke(&self) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
        inner.token = None;
        inner.last_seen = None;
        true
    }

    fn accepts(&self, headers: &HeaderMap) -> bool {
        let Some(given) =
            single_header(headers, AUTHORIZATION).and_then(|v| v.strip_prefix("Bearer "))
        else {
            return false;
        };
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let right = inner.token.as_ref().is_some_and(|t| t.hash == hash(given));
        if right {
            inner.last_seen = Some(now_sec());
        }
        right
    }
}

fn hash(token: &str) -> String {
    Blake2s256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub async fn status(State(state): State<AppState>) -> Response {
    let Ok(inner) = state.receiver.inner.lock() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Durum okunamadı.");
    };
    json_no_store(
        StatusCode::OK,
        &json!({
            "low_disk": state.core.is_low_disk(),
            "has_token": inner.token.is_some(),
            "created_at": inner.token.as_ref().map(|t| t.created_at),
            "last_seen": inner.last_seen,
        }),
    )
}

pub async fn create_token(State(state): State<AppState>) -> Response {
    match state.receiver.create() {
        Some(token) => json_no_store(StatusCode::OK, &json!({ "token": token })),
        None => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Anahtar oluşturulamadı."),
    }
}

pub async fn delete_token(State(state): State<AppState>) -> Response {
    if state.receiver.revoke() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        json_error(StatusCode::INTERNAL_SERVER_ERROR, "Anahtar silinemedi.")
    }
}

/// The only address that takes the receiver's token instead of a login.
pub async fn list_clips(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.receiver.accepts(&headers) {
        return json_error(StatusCode::UNAUTHORIZED, "Anahtar geçersiz.");
    }
    let list = || {
        let mut clips = Vec::new();
        for recording in state.core.list_recordings()? {
            if recording.status != RecordingStatus::Done {
                continue;
            }
            for clip in state.core.list_clips(Some(recording.id))? {
                clips.push(ReceiverClip::new(clip, &recording));
            }
        }
        Ok(ReceiverList {
            camera_rect: state.core.get_settings()?.camera_rect,
            clips,
        })
    };
    match list() {
        Ok(list) => json_no_store(StatusCode::OK, &list),
        Err(err) => map_core_error(err),
    }
}
