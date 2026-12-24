//! HTTP error responses. Git-protocol user errors (non-fast-forward, bad ref)
//! are *not* mapped here: they are reported as `unpack`/`ng` pkt-lines inside a
//! 200 response per the smart HTTP contract. Only transport/auth/routing errors
//! become HTTP error statuses.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

/// Why an import could not acquire its source. The code is a stable wire value
/// (`docs/IMPORT.md`): platforms decide between retrying and giving up by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportFailure {
    SourceNotAccessible,
    SourceRedirected,
    SourceNotSmartHttp,
    SourceUnavailable,
    SourceFetchFailed,
    SourceSnapshotUnavailable,
    SourceEmpty,
    SourceShallow,
    SourceLfs,
    TooLarge,
}

impl ImportFailure {
    pub fn code(self) -> &'static str {
        match self {
            Self::SourceNotAccessible => "source_not_accessible",
            Self::SourceRedirected => "source_redirected",
            Self::SourceNotSmartHttp => "source_not_smart_http",
            Self::SourceUnavailable => "source_unavailable",
            Self::SourceFetchFailed => "source_fetch_failed",
            Self::SourceSnapshotUnavailable => "source_snapshot_unavailable",
            Self::SourceEmpty => "source_empty",
            Self::SourceShallow => "source_shallow",
            Self::SourceLfs => "source_lfs_unsupported",
            Self::TooLarge => "import_too_large",
        }
    }
    fn status(self) -> StatusCode {
        match self {
            Self::SourceUnavailable | Self::SourceFetchFailed => StatusCode::SERVICE_UNAVAILABLE,
            Self::SourceSnapshotUnavailable => StatusCode::CONFLICT,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::SourceNotAccessible => "source is private, missing or requires credentials",
            Self::SourceRedirected => "source redirects; use its canonical HTTPS Git URL",
            Self::SourceNotSmartHttp => "source does not serve Git smart HTTP at this URL",
            Self::SourceUnavailable => "source is temporarily unreachable; retry",
            Self::SourceFetchFailed => {
                "source is reachable but Git acquisition failed; retry the fixed snapshot"
            }
            Self::SourceSnapshotUnavailable => "a pinned source object is no longer available",
            Self::SourceEmpty => "empty or unborn sources are unsupported",
            Self::SourceShallow => "shallow sources are unsupported; complete history is required",
            Self::SourceLfs => {
                "source history contains Git LFS pointers; import does not copy LFS payloads"
            }
            Self::TooLarge => "source exceeds the configured import limits",
        }
    }
}

#[derive(Debug)]
pub enum ApiError {
    Import(ImportFailure),
    NotFound(String),
    BadRequest(String),
    Unauthorized,
    Forbidden,
    IntrospectionUnavailable,
    ImportUnavailable(String),
    Conflict(String),
    PayloadTooLarge,
    UnsupportedMediaType(String),
    UnprocessableEntity(String),
    Store(Box<gitcask_store::StoreError>),
    Wal(Box<gitcask_wal::WalError>),
    Internal(String),
}

impl ApiError {
    pub fn status(&self) -> StatusCode {
        match self {
            ApiError::Import(failure) => failure.status(),
            ApiError::NotFound(_) => StatusCode::NOT_FOUND,
            ApiError::BadRequest(_) => StatusCode::BAD_REQUEST,
            ApiError::Unauthorized => StatusCode::UNAUTHORIZED,
            ApiError::Forbidden => StatusCode::FORBIDDEN,
            ApiError::IntrospectionUnavailable | ApiError::ImportUnavailable(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            ApiError::Conflict(_) => StatusCode::CONFLICT,
            ApiError::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ApiError::UnsupportedMediaType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ApiError::UnprocessableEntity(_) => StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::Store(error) => match error.as_ref() {
                gitcask_store::StoreError::Retryable(_) => StatusCode::SERVICE_UNAVAILABLE,
                gitcask_store::StoreError::NotFound { .. } => StatusCode::NOT_FOUND,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            },
            ApiError::Wal(error) => {
                if error.is_retryable() {
                    StatusCode::SERVICE_UNAVAILABLE
                } else if matches!(error.as_ref(), gitcask_wal::WalError::NotFound) {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            }
            ApiError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl ApiError {
    /// The plain-text body / SSE `error` packet message.
    pub fn message(&self) -> String {
        match self {
            ApiError::Import(failure) => format!("{}: {}", failure.code(), failure.message()),
            ApiError::NotFound(m) => format!("not found: {m}"),
            ApiError::BadRequest(m) => format!("bad request: {m}"),
            ApiError::Unauthorized => "unauthorized".to_string(),
            ApiError::Forbidden => "forbidden".to_string(),
            ApiError::IntrospectionUnavailable => "introspection service unavailable".to_string(),
            ApiError::ImportUnavailable(m) => format!("import unavailable: {m}"),
            ApiError::Conflict(m) => format!("conflict: {m}"),
            ApiError::PayloadTooLarge => "payload too large".to_string(),
            ApiError::UnsupportedMediaType(m) => format!("unsupported media type: {m}"),
            ApiError::UnprocessableEntity(m) => format!("unprocessable entity: {m}"),
            ApiError::Store(error) => match error.as_ref() {
                gitcask_store::StoreError::NotFound { key } => format!("not found: {key}"),
                _ => format!("internal error: {error}"),
            },
            ApiError::Wal(error) => match error.as_ref() {
                gitcask_wal::WalError::NotFound => "not found: repository not found".to_string(),
                _ => format!("internal error: wal: {error}"),
            },
            ApiError::Internal(m) => format!("internal error: {m}"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let msg = self.message();
        let status = self.status();
        // Every 5xx is an operator-facing event: log it with its text (the
        // access log carries status only; a 500 whose reason lives solely in
        // the client's terminal is undebuggable).
        if status.is_server_error() {
            tracing::warn!(status = status.as_u16(), error = %msg, "request failed");
        }
        let mut resp = if let Self::Import(failure) = &self {
            (
                status,
                axum::Json(serde_json::json!({
                    "error": failure.code(),
                    "retryable": status == StatusCode::SERVICE_UNAVAILABLE,
                    "message": failure.message(),
                })),
            )
                .into_response()
        } else if status == StatusCode::SERVICE_UNAVAILABLE {
            (
                status,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                if matches!(self, Self::IntrospectionUnavailable) {
                    r#"{"error":"introspection_unavailable","retryable":true}"#
                } else if matches!(self, Self::ImportUnavailable(_)) {
                    r#"{"error":"import_unavailable","retryable":true}"#
                } else {
                    r#"{"error":"store_unavailable","retryable":true}"#
                },
            )
                .into_response()
        } else {
            (status, msg).into_response()
        };
        // 503s are transient by contract (store or authentication service):
        // say when to come back.
        if status == StatusCode::SERVICE_UNAVAILABLE {
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static(
                    if matches!(self, Self::IntrospectionUnavailable) {
                        "5"
                    } else {
                        "15"
                    },
                ),
            );
        }
        if status == StatusCode::UNAUTHORIZED {
            resp.headers_mut().insert(
                axum::http::header::WWW_AUTHENTICATE,
                axum::http::HeaderValue::from_static("Basic realm=\"gitcask\""),
            );
        }
        resp
    }
}

impl From<gitcask_store::StoreError> for ApiError {
    fn from(e: gitcask_store::StoreError) -> Self {
        ApiError::Store(Box::new(e))
    }
}

impl From<gitcask_wal::WalError> for ApiError {
    fn from(e: gitcask_wal::WalError) -> Self {
        ApiError::Wal(Box::new(e))
    }
}

impl From<crate::auth::AuthError> for ApiError {
    fn from(error: crate::auth::AuthError) -> Self {
        match error {
            crate::auth::AuthError::Unauthorized => ApiError::Unauthorized,
            crate::auth::AuthError::Forbidden => ApiError::Forbidden,
            crate::auth::AuthError::NotFound => ApiError::NotFound("repository".into()),
            crate::auth::AuthError::IntrospectionUnavailable => ApiError::IntrospectionUnavailable,
        }
    }
}

impl From<gitcask_git::GitError> for ApiError {
    fn from(error: gitcask_git::GitError) -> Self {
        let message = error.to_string();
        match error {
            gitcask_git::GitError::InvalidInput(_) | gitcask_git::GitError::Protocol(_) => {
                ApiError::BadRequest(message)
            }
            gitcask_git::GitError::RefConflict { .. } => ApiError::Conflict(message),
            _ => {
                tracing::error!(error = message, "git operation failed");
                ApiError::Internal(format!("git: {message}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authentication_errors_keep_their_http_status() {
        assert_eq!(
            ApiError::from(crate::auth::AuthError::Unauthorized).status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            ApiError::from(crate::auth::AuthError::Forbidden).status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            ApiError::from(crate::auth::AuthError::NotFound).status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn import_failures_carry_a_stable_code_and_say_whether_to_retry() {
        for (failure, status, code, retryable) in [
            (
                ImportFailure::SourceNotAccessible,
                422,
                "source_not_accessible",
                false,
            ),
            (
                ImportFailure::SourceFetchFailed,
                503,
                "source_fetch_failed",
                true,
            ),
            (ImportFailure::TooLarge, 413, "import_too_large", false),
        ] {
            let response = ApiError::Import(failure).into_response();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers().contains_key("retry-after"), retryable);
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], code);
            assert_eq!(body["retryable"], retryable);
        }
    }

    #[test]
    fn unauthorized_response_carries_the_git_basic_challenge() {
        let response = ApiError::Unauthorized.into_response();
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok()),
            Some("Basic realm=\"gitcask\"")
        );
    }

    #[tokio::test]
    async fn introspection_unavailable_is_retryable_without_a_credential_challenge() {
        let response =
            ApiError::from(crate::auth::AuthError::IntrospectionUnavailable).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get("retry-after").unwrap(), "5");
        assert!(!response.headers().contains_key("www-authenticate"));
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            &body[..],
            br#"{"error":"introspection_unavailable","retryable":true}"#
        );
    }

    #[test]
    fn git_errors_separate_client_input_from_server_failures() {
        assert_eq!(
            ApiError::from(gitcask_git::GitError::Protocol("bad pkt-line".into())).status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            ApiError::from(gitcask_git::GitError::Io(std::io::Error::other(
                "git missing"
            )))
            .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
