use crate::auth::flatten_translations;
use crate::config::Config;
use crate::error::AppResult;
use crate::settings::Settings;
use minijinja::Environment;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Clone)]
pub struct AppState {
    pub inner: Arc<AppStateInner>,
}

pub struct AppStateInner {
    pub config: Config,
    pub media_root: std::path::PathBuf,
    pub pool: Option<PgPool>,
    pub demo_mode: bool,
    pub demo: Option<crate::demo::DemoLibrary>,
    pub demo_jobs: crate::demo::DemoJobs,
    pub ai_tagger: Option<crate::ai_tagger::AiTaggerState>,
    pub ai_tagger_jobs: std::sync::Arc<crate::ai_tagger::jobs::JobManager>,
    pub settings: RwLock<Settings>,
    pub templates: Environment<'static>,
    pub translations_arc: std::sync::Arc<HashMap<String, String>>,
    pub translations_json_arc: std::sync::Arc<str>,
    pub onboarding_required: std::sync::atomic::AtomicBool,
    pub setup_token: Option<String>,
    pub service_worker_js: Option<std::sync::Arc<str>>,
    /// Content hash of frontend/static, used to version asset URLs.
    pub static_rev: std::sync::Arc<str>,
    /// Revision-keyed cache for expensive read-only JSON responses.
    pub caches: crate::cache::ResponseCache,
}

/// Hash the frontend static tree so every deploy changes the `?v=` query on
/// linked assets. Uses file contents (small files) rather than timestamps so
/// it survives image builds and rsync.
fn compute_static_rev(frontend_dir: &std::path::Path) -> String {
    use std::hash::{Hash, Hasher};
    fn walk(
        dir: &std::path::Path,
        base: &std::path::Path,
        out: &mut Vec<(String, std::path::PathBuf)>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if meta.is_dir() {
                walk(&path, base, out);
            } else if meta.is_file() {
                out.push((rel, path));
            }
        }
    }
    let base = frontend_dir.join("static");
    let mut files = Vec::new();
    walk(&base, &base, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (rel, path) in files {
        rel.hash(&mut hasher);
        match std::fs::read(&path) {
            Ok(bytes) if bytes.len() <= 2 * 1024 * 1024 => bytes.hash(&mut hasher),
            Ok(bytes) => bytes.len().hash(&mut hasher),
            Err(_) => 0u8.hash(&mut hasher),
        }
    }
    format!("{:016x}", hasher.finish())
}

impl AppState {
    pub async fn new(config: Config) -> AppResult<Self> {
        let pool = if config.demo_mode {
            None
        } else {
            match &config.database_url {
                Some(url) => Some(crate::db::connect(url).await?),
                None => None,
            }
        };
        let onboarding_required = if config.demo_mode {
            false
        } else {
            match &pool {
                Some(pool) => !crate::db::is_onboarded(pool).await?,
                None => true,
            }
        };
        let mut settings = Settings {
            app_name: config.app_name.clone(),
            ..Settings::default()
        };
        if config.demo_mode {
            settings = crate::demo::load_settings(&config.data_dir)?;
        } else if let Some(pool) = &pool {
            if !onboarding_required {
                settings = crate::db::load_settings(pool).await?;
            }
        }
        if !config.demo_mode && onboarding_required {
            // Until setup completes, only the onboarding routes should be public.
            settings.require_auth = true;
        }
        let demo = if config.demo_mode {
            Some(
                crate::demo::DemoLibrary::scan(config.media_dir.clone(), config.data_dir.clone())
                    .await?,
            )
        } else {
            None
        };

        let templates = build_templates(&config.frontend_dir)?;
        let (translations, translations_json) =
            load_translations(&config.frontend_dir, &settings.language)?;

        let demo_mode = config.demo_mode;
        let ai_tagger = Some(crate::ai_tagger::new_state(config.data_dir.clone()));
        let ai_tagger_jobs = std::sync::Arc::new(crate::ai_tagger::jobs::JobManager::new(
            config.data_dir.clone(),
        ));
        let media_root = config
            .media_dir
            .canonicalize()
            .unwrap_or_else(|_| config.media_dir.clone());
        let setup_token = if onboarding_required {
            let path = config.data_dir.join("setup_token");
            let token = std::fs::read_to_string(&path)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    std::env::var("BLOMBOORU_SETUP_TOKEN")
                        .ok()
                        .filter(|value| !value.is_empty())
                })
                .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
            if !path.exists() {
                match std::fs::write(&path, token.as_bytes()) {
                    Ok(()) => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            if let Err(error) = std::fs::set_permissions(
                                &path,
                                std::fs::Permissions::from_mode(0o600),
                            ) {
                                tracing::warn!(%error, "could not chmod setup token file {}", path.display());
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not persist setup token to {}; the token logged next is the only copy unless BLOMBOORU_SETUP_TOKEN is set", path.display());
                    }
                }
            }
            tracing::warn!(
                "One-time setup token: {token} (also written to {})",
                path.display()
            );
            Some(token)
        } else {
            None
        };
        let static_rev: std::sync::Arc<str> =
            std::sync::Arc::from(compute_static_rev(&config.frontend_dir));
        let service_worker_js = std::fs::read_to_string(config.frontend_dir.join("static/sw.js"))
            .ok()
            .map(|content| {
                std::sync::Arc::from(
                    content
                        .replace("__APP_VERSION__", env!("CARGO_PKG_VERSION"))
                        .replace("__STATIC_REV__", static_rev.as_ref())
                        .replace("__DEBUG__", "false"),
                )
            });
        Ok(Self {
            inner: Arc::new(AppStateInner {
                config,
                media_root,
                service_worker_js,
                static_rev,
                pool,
                demo_mode,
                demo,
                demo_jobs: crate::demo::DemoJobs::default(),
                ai_tagger,
                ai_tagger_jobs,
                settings: RwLock::new(settings),
                templates,
                translations_arc: std::sync::Arc::new(translations.clone()),
                translations_json_arc: std::sync::Arc::from(
                    serde_json::to_string(&translations_json).unwrap_or_else(|_| "{}".into()),
                ),
                onboarding_required: std::sync::atomic::AtomicBool::new(onboarding_required),
                setup_token,
                caches: crate::cache::ResponseCache::new(),
            }),
        })
    }

    pub fn pool(&self) -> AppResult<&PgPool> {
        self.inner.pool.as_ref().ok_or_else(|| {
            crate::error::AppError::Internal(
                "Database is not configured. Set DATABASE_URL before completing setup.".into(),
            )
        })
    }
}

fn build_templates(frontend_dir: &std::path::Path) -> AppResult<Environment<'static>> {
    let mut env = Environment::new();
    env.set_loader(minijinja::path_loader(frontend_dir.join("templates")));
    env.set_auto_reload(cfg!(debug_assertions));
    env.add_filter("random", |value: minijinja::Value| -> minijinja::Value {
        let len = value.len().unwrap_or(0);
        if len == 0 {
            return minijinja::Value::from(0);
        }
        let index = (uuid::Uuid::new_v4().as_u128() % len as u128) as usize;
        value
            .get_item_by_index(index)
            .unwrap_or(minijinja::Value::from(1))
    });
    Ok(env)
}

fn load_translations(
    frontend_dir: &std::path::Path,
    language: &str,
) -> AppResult<(HashMap<String, String>, serde_json::Value)> {
    let locales_dir = frontend_dir.join("static/locales");
    let mut path = locales_dir.join(format!("{language}.json"));
    if !path.is_file() {
        path = locales_dir.join("en.json");
    }
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let mut translations = HashMap::new();
    flatten_translations(&value, "", &mut translations);
    Ok((translations, value))
}
