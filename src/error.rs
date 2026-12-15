use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("Template error: {0}")]
    Template(#[from] minijinja::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    BadRequest(String),

    #[error("Not authenticated")]
    Unauthorized,

    #[error("Forbidden")]
    Forbidden,

    #[error("Not found")]
    NotFound,

    #[error("Conflict: {0}")]
    Conflict(String),

    #[error("Payload too large")]
    PayloadTooLarge,

    #[error("{0}")]
    TooManyRequests(String),

    #[error("Internal server error: {0}")]
    Internal(String),
    #[error("Migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("{0}")]
    Anyhow(#[from] anyhow::Error),
    #[error("Serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Authentication error: {0}")]
    PasswordHash(String),
    /// Error returned by an external AI tagger integration with an explicit
    /// HTTP status and i18n detail key (upstream returns message_key as detail).
    #[error("{1}")]
    External(StatusCode, String),
    #[error("Token error: {0}")]
    Jwt(#[from] jsonwebtoken::errors::Error),
    #[error("Image processing error: {0}")]
    Image(#[from] image::ImageError),
}

impl AppError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Database(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Template(_)
            | Self::Io(_)
            | Self::Internal(_)
            | Self::Json(_)
            | Self::PasswordHash(_)
            | Self::Jwt(_)
            | Self::Image(_)
            | Self::Migration(_)
            | Self::Anyhow(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::TooManyRequests(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::External(status, _) => *status,
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Database(error) => {
                tracing::error!("database error: {error}");
                "Database operation failed".into()
            }
            Self::Template(error) => {
                tracing::error!("template error: {error}");
                "Failed to render page".into()
            }
            Self::Io(error) => {
                tracing::error!("I/O error: {error}");
                "File operation failed".into()
            }
            Self::Internal(error) => error.clone(),
            Self::Json(error) => {
                tracing::error!("serialization error: {error}");
                "Processing failed".into()
            }
            Self::PasswordHash(error) => {
                tracing::error!("password hashing error: {error}");
                "Password processing failed".into()
            }
            Self::Jwt(error) => {
                tracing::error!("token error: {error}");
                "Token processing failed".into()
            }
            Self::Image(error) => {
                tracing::error!("image error: {error}");
                "Image processing failed".into()
            }
            Self::Migration(error) => {
                tracing::error!("migration error: {error}");
                "Database migration failed".into()
            }
            Self::Anyhow(error) => {
                tracing::error!("startup error: {error}");
                "Startup failed".into()
            }
            Self::BadRequest(error) | Self::Conflict(error) => error.clone(),
            other => other.to_string(),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status();
        let mut response = (status, Json(json!({ "detail": self.detail() }))).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert("WWW-Authenticate", "Bearer".parse().unwrap());
        }
        response
    }
}

pub type AppResult<T> = Result<T, AppError>;
