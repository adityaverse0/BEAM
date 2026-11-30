use crate::http::server::common::collect_to_json::{parse_json_bytes, read_body_limited};
use crate::http::server::common::error::AppError;
use crate::http::server::common::query::parse_query;
use crate::http::server::common::response::{empty_body, BoxedBody};
use crate::http::server::{AppState, RequestClientInfo};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use serde::Deserialize;
use tokio::sync::mpsc;

/// Maximum request body size accepted by the internal `show` endpoint (64 KiB).
const MAX_SHOW_BODY_BYTES: usize = 64 * 1024;

/// Configuration for application-internal endpoints.
pub struct InternalConfig {
    /// Token required by the show route.
    pub show_token: String,

    /// Channel on which the server emits internal events to the application.
    pub event_tx: mpsc::Sender<InternalEvent>,
}

/// Events emitted by application-internal endpoints.
#[derive(Debug)]
pub enum InternalEvent {
    /// Another application instance requested the running application to show itself.
    Show {
        /// Command-line arguments forwarded by the other application instance.
        args: Vec<String>,
    },
}

pub(crate) struct InternalState {
    show_token: String,
    event_tx: mpsc::Sender<InternalEvent>,
}

impl InternalState {
    pub(crate) fn new(config: InternalConfig) -> Self {
        Self {
            show_token: config.show_token,
            event_tx: config.event_tx,
        }
    }
}

#[derive(Default, Deserialize)]
struct ShowRequest {
    #[serde(default)]
    args: Vec<String>,
}

pub(crate) async fn show(
    req: Request<Incoming>,
    state: AppState,
    client_info: RequestClientInfo,
) -> Result<Response<BoxedBody>, AppError> {
    let Some(internal) = &state.internal else {
        return Err(AppError::Status(StatusCode::NOT_FOUND));
    };

    if !client_info.ip.ip.to_canonical().is_loopback() {
        return Err(AppError::Message(
            StatusCode::FORBIDDEN,
            "Loopback connections only".to_string(),
        ));
    }

    let query = parse_query(req.uri().query());
    let provided_token = query.get("token").map(String::as_bytes).unwrap_or(&[]);
    if !constant_time_eq(provided_token, internal.show_token.as_bytes()) {
        return Err(AppError::Message(
            StatusCode::FORBIDDEN,
            "Invalid token".to_string(),
        ));
    }

    let body = read_body_limited(req.into_body(), MAX_SHOW_BODY_BYTES).await?;
    let payload = if body.is_empty() {
        ShowRequest::default()
    } else {
        parse_json_bytes::<ShowRequest>(&body)?
    };

    let _ = internal
        .event_tx
        .send(InternalEvent::Show { args: payload.args })
        .await;

    let mut response = Response::new(empty_body());
    *response.status_mut() = StatusCode::OK;
    Ok(response)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::constant_time_eq;

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq(b"show-token", b"show-token"));
        assert!(!constant_time_eq(b"show-token", b"wrong-token"));
        assert!(!constant_time_eq(b"show-token", b"show-toke"));
        assert!(!constant_time_eq(b"", b"show-token"));
        assert!(constant_time_eq(b"", b""));
    }
}
