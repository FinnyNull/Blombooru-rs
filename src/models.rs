use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub token_version: i32,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct Media {
    pub id: i64,
    pub filename: String,
    pub path: String,
    pub transcoded_path: Option<String>,
    pub thumbnail_path: Option<String>,
    pub hash: String,
    pub file_type: String,
    pub mime_type: String,
    pub file_size: i64,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub duration: Option<f64>,
    pub rating: String,
    pub star_rating: f32,
    pub uploaded_at: DateTime<Utc>,
    pub custom_date: DateTime<Utc>,
    pub is_shared: bool,
    pub share_uuid: Option<Uuid>,
    pub share_ai_metadata: bool,
    pub share_language: Option<String>,
    pub source: Option<String>,
    pub description: Option<String>,
    pub parent_id: Option<i64>,
    pub parent_sort_position: Option<i32>,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct Tag {
    pub id: i64,
    pub name: String,
    pub category: String,
    pub rating: Option<String>,
    pub post_count: i32,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize)]
pub struct TagResponse {
    pub id: i64,
    pub name: String,
    pub category: String,
    pub rating: String,
    pub post_count: i32,
    // Defaults stay for deserialization compatibility; skip emitting default
    // values so gallery payloads don't repeat unchanged fields.
    #[serde(default, skip_serializing_if = "is_false")]
    pub implied: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub implied_by: Vec<Vec<String>>,
}

impl From<Tag> for TagResponse {
    fn from(tag: Tag) -> Self {
        Self {
            id: tag.id,
            name: tag.name,
            category: tag.category,
            rating: tag.rating.unwrap_or_else(|| "none".into()),
            post_count: tag.post_count,
            implied: false,
            implied_by: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaResponse {
    pub id: i64,
    pub filename: String,
    pub path: String,
    pub transcoded_path: Option<String>,
    pub thumbnail_path: Option<String>,
    pub hash: String,
    pub file_type: String,
    pub mime_type: String,
    pub file_size: i64,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub duration: Option<f64>,
    pub rating: String,
    pub star_rating: f32,
    pub uploaded_at: DateTime<Utc>,
    pub custom_date: DateTime<Utc>,
    pub is_shared: bool,
    pub share_uuid: Option<Uuid>,
    pub share_language: Option<String>,
    pub source: Option<String>,
    pub description: Option<String>,
    pub parent_id: Option<i64>,
    pub parent_sort_position: Option<i32>,
    pub has_children: bool,
    #[serde(default)]
    pub child_count: usize,
    pub tags: Vec<TagResponse>,
}

impl MediaResponse {
    pub fn from_media(media: Media, tags: Vec<Tag>, has_children: bool) -> Self {
        Self {
            id: media.id,
            filename: media.filename,
            path: media.path,
            transcoded_path: media.transcoded_path,
            thumbnail_path: media.thumbnail_path,
            hash: media.hash,
            file_type: media.file_type,
            mime_type: media.mime_type,
            file_size: media.file_size,
            width: media.width,
            height: media.height,
            duration: media.duration,
            rating: media.rating,
            star_rating: media.star_rating,
            uploaded_at: media.uploaded_at,
            custom_date: media.custom_date,
            is_shared: media.is_shared,
            share_uuid: media.share_uuid,
            share_language: media.share_language,
            source: media.source,
            description: media.description,
            parent_id: media.parent_id,
            parent_sort_position: media.parent_sort_position,
            has_children,
            child_count: 0,
            tags: tags.into_iter().map(TagResponse::from).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaDetailResponse {
    #[serde(flatten)]
    pub media: MediaResponse,
    pub description_html: Option<String>,
    pub hierarchy: Vec<MediaResponse>,
    pub share_ai_metadata: bool,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct Album {
    pub id: i64,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_modified: DateTime<Utc>,
    pub cached_rating: String,
    pub cached_media_count: i32,
    pub cached_direct_media_count: i32,
    pub sort_position: Option<i32>,
    pub default_sort: Option<String>,
    pub default_order: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AlbumResponse {
    pub id: i64,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_modified: DateTime<Utc>,
    pub rating: String,
    pub media_count: i32,
    pub children_count: i32,
    pub parent_ids: Vec<i64>,
    pub default_sort: Option<String>,
    pub default_order: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AlbumListResponse {
    pub id: i64,
    pub name: String,
    pub last_modified: DateTime<Utc>,
    pub thumbnail_paths: Vec<String>,
    pub thumbnail_ratings: Vec<String>,
    pub rating: String,
    pub media_count: i32,
    pub parent_path: Option<String>,
}

/// Distinguishes an omitted field (`None`) from an explicit `null` (`Some(None)`).
fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Deserialize)]
pub struct MediaUpdate {
    pub rating: Option<String>,
    pub star_rating: Option<f32>,
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub source: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub parent_id: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    pub custom_date: Option<Option<DateTime<Utc>>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MediaIds {
    pub media_ids: Vec<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AlbumCreate {
    pub name: String,
    pub parent_album_id: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AlbumUpdate {
    pub name: Option<String>,
    pub parent_album_id: Option<i64>,
    pub default_sort: Option<String>,
    pub default_order: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TagCreate {
    pub name: String,
    pub category: Option<String>,
    pub rating: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OnboardingRequest {
    pub app_name: String,
    pub admin_username: String,
    pub admin_password: String,
    #[serde(default)]
    pub setup_token: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub token_type: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListResponse<T> {
    pub items: Vec<T>,
    pub total: i64,
    pub unfiltered_total: i64,
    pub page: i64,
    pub pages: i64,
}

/// Neighbours of a media item inside a gallery context (filter + sort).
/// `None` fields mean the item is the first/last in that context, or that it
/// is not part of the context at all.
#[derive(Debug, Clone, Default, FromRow, Serialize)]
pub struct AdjacentMedia {
    pub prev_id: Option<i64>,
    pub prev_hash: Option<String>,
    pub prev_rating: Option<String>,
    pub next_id: Option<i64>,
    pub next_hash: Option<String>,
    pub next_rating: Option<String>,
}
