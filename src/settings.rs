use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub app_name: String,
    pub require_auth: bool,
    pub theme: String,
    pub language: String,
    pub items_per_page: i64,
    pub default_sort: String,
    pub default_order: String,
    pub popular_tags_mode: String,
    pub popular_tags_limit: i64,
    pub sidebar_filter_mode: String,
    pub blur_explicit_thumbnails: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            app_name: "Blombooru".into(),
            require_auth: false,
            theme: "default_dark".into(),
            language: "en".into(),
            items_per_page: 50,
            default_sort: "uploaded_at".into(),
            default_order: "desc".into(),
            popular_tags_mode: "current_page".into(),
            popular_tags_limit: 20,
            sidebar_filter_mode: "rating".into(),
            blur_explicit_thumbnails: false,
            extra: default_extra(),
        }
    }
}

fn default_extra() -> BTreeMap<String, Value> {
    let value = serde_json::json!({
        "external_share_url": null,
        "redis": { "enabled": false, "host": "redis", "port": 6379, "db": 0, "password": "" },
        "shared_tags": { "enabled": false, "host": "shared-tag-db", "port": 5432, "name": "shared_tags", "user": "postgres", "password": "" },
        "similarity_weights": { "artist": 5.0, "character": 4.0, "general": 1.0, "copyright": 0.5, "meta": 0.05 },
        "booru_proxy_url": "",
        "media_type_tags": { "image": [], "gif": [], "video": [] },
        "auto_apply_ai_tags": false,
        "wd_tagger": {
            "general_threshold": 0.17,
            "character_threshold": 0.27,
            "copyright_threshold": 0.24,
            "style_threshold": 0.15,
            "meta_threshold": 0.17,
            "rating_threshold": 0.41,
            "model_name": "pixai-tagger-v1.0",
            "blacklisted_tags": [],
            "blacklisted_categories": []
        },
        "custom_background": {
            "enabled": false, "media_id": null, "uploaded_filename": null, "blur": 0, "brightness": 100,
            "saturation": 100, "contrast": 100, "zoom": 100, "size": "cover",
            "position_x": 50, "position_y": 50, "opacity": 30
        },
        "database": { "host": "local", "port": 5432, "name": "blombooru", "user": "postgres", "password": "***" },
        "first_run": false,
        "last_seen_version": env!("CARGO_PKG_VERSION"),
        "keybindings": { "bindings": {} }
    });
    value
        .as_object()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SettingsUpdate {
    pub app_name: Option<String>,
    pub require_auth: Option<bool>,
    pub theme: Option<String>,
    pub language: Option<String>,
    pub items_per_page: Option<i64>,
    pub default_sort: Option<String>,
    pub default_order: Option<String>,
    pub popular_tags_mode: Option<String>,
    pub popular_tags_limit: Option<i64>,
    pub sidebar_filter_mode: Option<String>,
    pub blur_explicit_thumbnails: Option<bool>,
    /// Flattened extras (external_share_url, shared_tags, keybindings, …) that
    /// the admin settings form posts back unchanged.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl SettingsUpdate {
    pub fn apply(&self, settings: &mut Settings) {
        if let Some(value) = &self.app_name {
            settings.app_name = value.clone();
        }
        if let Some(value) = self.require_auth {
            settings.require_auth = value;
        }
        if let Some(value) = &self.theme {
            settings.theme = value.clone();
        }
        if let Some(value) = &self.language {
            settings.language = value.clone();
        }
        if let Some(value) = self.items_per_page {
            settings.items_per_page = value.clamp(1, 500);
        }
        if let Some(value) = &self.default_sort {
            settings.default_sort = value.clone();
        }
        if let Some(value) = &self.default_order {
            settings.default_order = value.clone();
        }
        if let Some(value) = &self.popular_tags_mode {
            settings.popular_tags_mode = value.clone();
        }
        if let Some(value) = self.popular_tags_limit {
            settings.popular_tags_limit = value.clamp(1, 200);
        }
        if let Some(value) = &self.sidebar_filter_mode {
            settings.sidebar_filter_mode = value.clone();
        }
        if let Some(value) = self.blur_explicit_thumbnails {
            settings.blur_explicit_thumbnails = value;
        }
        for (key, value) in &self.extra {
            settings.extra.insert(key.clone(), value.clone());
        }
    }
}
