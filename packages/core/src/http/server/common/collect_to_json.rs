use crate::http::server::common::error::AppError;
use bytes::Bytes;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::{Body, Incoming};
use hyper::StatusCode;
use serde::de::DeserializeOwned;

/// Maximum JSON request body size accepted by HTTP server endpoints (1 MiB).
pub(crate) const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;

pub(crate) trait CollectToJson {
    async fn collect_to_json<T: DeserializeOwned>(self) -> Result<T, AppError>;
}

impl CollectToJson for Incoming {
    async fn collect_to_json<T: DeserializeOwned>(self) -> Result<T, AppError> {
        let bytes = read_body_limited(self, MAX_JSON_BODY_BYTES).await?;
        parse_json_bytes(&bytes)
    }
}

pub(crate) async fn read_body_limited<B>(body: B, max_bytes: usize) -> Result<Bytes, AppError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let collected = Limited::new(body, max_bytes)
        .collect()
        .await
        .map_err(|err| {
            if err.is::<LengthLimitError>() {
                AppError::Message(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Request body too large".to_string(),
                )
            } else if let Ok(hyper_err) = err.downcast::<hyper::Error>() {
                AppError::Hyper(*hyper_err)
            } else {
                AppError::BadRequest("Failed to read request body".to_string())
            }
        })?;
    Ok(collected.to_bytes())
}

pub(crate) fn parse_json_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, AppError> {
    serde_json::from_slice::<T>(bytes).map_err(|err| {
        tracing::warn!("Failed to parse JSON body: {err:#}");
        AppError::BadRequest("Invalid JSON body".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::Full;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Payload {
        value: String,
    }

    #[tokio::test]
    async fn accepts_body_within_limit() {
        let json = br#"{"value":"ok"}"#;
        let bytes = read_body_limited(Full::new(Bytes::from_static(json)), json.len())
            .await
            .unwrap();
        let parsed: Payload = parse_json_bytes(&bytes).unwrap();
        assert_eq!(
            parsed,
            Payload {
                value: "ok".to_string()
            }
        );
    }

    #[tokio::test]
    async fn rejects_body_exceeding_limit_with_413() {
        let body = Bytes::from(vec![b'a'; 65]);
        let err = read_body_limited(Full::new(body), 64).await.unwrap_err();
        match err {
            AppError::Message(status, _) => assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE),
            other => panic!("Expected 413 Message error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_invalid_json_with_400() {
        let bytes = read_body_limited(Full::new(Bytes::from_static(b"{not-json")), 64)
            .await
            .unwrap();
        let err = parse_json_bytes::<Payload>(&bytes).unwrap_err();
        assert!(matches!(err, AppError::BadRequest(_)));
    }
}
