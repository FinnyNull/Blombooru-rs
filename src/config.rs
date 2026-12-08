use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub database_url: Option<String>,
    pub secret_key: Vec<u8>,
    pub data_dir: PathBuf,
    pub media_dir: PathBuf,
    pub frontend_dir: PathBuf,
    pub max_upload_mb: u64,
    pub cookie_secure: bool,
    pub app_name: String,
    pub demo_mode: bool,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let _ = dotenvy::dotenv();
        let data_dir = PathBuf::from(std::env::var("DATA_DIR").unwrap_or_else(|_| "data".into()));
        let media_dir =
            PathBuf::from(std::env::var("MEDIA_DIR").unwrap_or_else(|_| "data/media".into()));
        let frontend_dir =
            PathBuf::from(std::env::var("FRONTEND_DIR").unwrap_or_else(|_| "frontend".into()));
        ensure_dir(&data_dir);
        for name in [
            "original",
            "original/Images",
            "original/Video",
            "cache",
            "thumbnails",
            "transcoded",
        ] {
            ensure_dir(&media_dir.join(name));
        }

        let secret_key = match std::env::var("SECRET_KEY")
            .ok()
            .filter(|value| !value.is_empty())
        {
            Some(value) if value.len() >= 32 => value.into_bytes(),
            Some(_) => anyhow::bail!("SECRET_KEY must contain at least 32 characters"),
            None => match load_or_create_secret(&data_dir) {
                Ok(secret) => secret,
                Err(error) => {
                    eprintln!(
                        "warning: cannot load or create {}/secret.key ({error}); using an ephemeral secret for this process only - set SECRET_KEY in the environment to persist sessions across restarts",
                        data_dir.display()
                    );
                    generate_secret()
                }
            },
        };

        let database_url = std::env::var("DATABASE_URL")
            .ok()
            .filter(|value| !value.is_empty());
        let demo_mode = std::env::var("DEMO_MODE")
            .ok()
            .and_then(|value| value.parse::<bool>().ok())
            .unwrap_or(database_url.is_none());

        let mut host = std::env::var("HOST")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| {
                // Without a database the app runs as an unauthenticated local
                // gallery; default to loopback so it is not exposed by accident.
                if demo_mode {
                    "127.0.0.1".into()
                } else {
                    "0.0.0.0".into()
                }
            });
        // Demo mode has no accounts, so it must never listen on a public
        // interface even when HOST was configured.
        if demo_mode && !matches!(host.as_str(), "127.0.0.1" | "::1" | "localhost") {
            eprintln!(
                "DEMO_MODE has no authentication; forcing HOST=127.0.0.1 (configured {host})"
            );
            host = "127.0.0.1".into();
        }

        Ok(Self {
            host,
            port: std::env::var("PORT")
                .ok()
                .and_then(|value| value.parse().ok())
                .or_else(|| {
                    std::env::var("APP_PORT")
                        .ok()
                        .and_then(|value| value.parse().ok())
                })
                .unwrap_or(8080),
            database_url,
            secret_key,
            data_dir,
            media_dir,
            frontend_dir,
            max_upload_mb: std::env::var("MAX_UPLOAD_MB")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(512),
            cookie_secure: std::env::var("COOKIE_SECURE")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(false),
            app_name: std::env::var("APP_NAME").unwrap_or_else(|_| "Blombooru".into()),
            demo_mode,
        })
    }
}

/// Best-effort directory creation for container setups where volumes may
/// be owned by a different uid, read-only, or SELinux-labelled: warn and
/// let startup continue (writes will surface their own errors later)
/// instead of crash-looping before the server can even explain itself.
pub(crate) fn ensure_dir(path: &std::path::Path) {
    if let Err(error) = std::fs::create_dir_all(path) {
        eprintln!(
            "warning: could not create directory {} ({error}); continuing - writes to it may fail until permissions are fixed",
            path.display()
        );
    }
}

pub(crate) fn generate_secret() -> Vec<u8> {
    (0..4)
        .map(|_| uuid::Uuid::new_v4().simple().to_string())
        .collect::<String>()
        .into_bytes()
}

fn load_or_create_secret(data_dir: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    let path = data_dir.join("secret.key");
    if path.exists() {
        let secret = std::fs::read(path)?;
        if secret.len() < 32 {
            anyhow::bail!("secret.key is shorter than 32 bytes; regenerate it");
        }
        return Ok(secret);
    }
    let secret = generate_secret();
    std::fs::write(&path, &secret)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(secret)
}
