use super::{
    runtime::{finish_download, start_download, take_download},
    AiTaggerState, MODEL_FILES, MODEL_NAME, MODEL_REPO, MODEL_SIZE_BYTES,
};
use crate::error::{AppError, AppResult};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct DownloadTask {
    pub sender: tokio::sync::broadcast::Sender<Value>,
    pub token: CancellationToken,
}

pub async fn ensure_download_started(state: &AiTaggerState) -> AppResult<DownloadTask> {
    if let Some(task) = start_download(state) {
        let worker_state = state.clone();
        let worker_task = task.clone();
        tokio::spawn(async move {
            let result = download_model(&worker_state, &worker_task).await;
            if let Err(error) = result {
                let _ = worker_task.sender.send(json!({
                    "type": "error",
                    "error": error.to_string()
                }));
            }
            finish_download(&worker_state);
        });
        return Ok(task);
    }
    take_download(state).ok_or_else(|| {
        AppError::Conflict("The model download finished before it could be attached".into())
    })
}

async fn download_model(state: &AiTaggerState, task: &DownloadTask) -> AppResult<()> {
    let model_dir = state.model_dir();
    tokio::fs::create_dir_all(&model_dir).await?;
    let client = reqwest::Client::builder()
        .user_agent("blombooru-rs/0.1.0")
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| AppError::Internal(error.to_string()))?;
    let started = Instant::now();
    let mut downloaded_bytes = 0_u64;
    let mut last_progress = Instant::now();

    for (file_index, filename) in MODEL_FILES.iter().enumerate() {
        if task.token.is_cancelled() {
            let _ = task.sender.send(json!({ "type": "cancelled" }));
            return Ok(());
        }
        let url = format!("https://huggingface.co/{MODEL_REPO}/resolve/main/{filename}");
        let response = client
            .get(&url)
            .send()
            .await
            .map_err(|error| AppError::Internal(format!("Download request failed: {error}")))?;
        if !response.status().is_success() {
            return Err(AppError::Internal(format!(
                "Hugging Face returned HTTP {}",
                response.status()
            )));
        }
        let file_total = response.content_length().unwrap_or(0);
        let destination = model_dir.join(filename);
        let temporary = model_dir.join(format!("{filename}.part"));
        let mut file = tokio::fs::File::create(&temporary).await?;
        let mut file_downloaded = 0_u64;
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| AppError::Internal(format!("Download interrupted: {error}")))?
        {
            if task.token.is_cancelled() {
                drop(file);
                let _ = tokio::fs::remove_file(&temporary).await;
                let _ = task.sender.send(json!({ "type": "cancelled" }));
                return Ok(());
            }
            file.write_all(&chunk).await?;
            file_downloaded += chunk.len() as u64;
            downloaded_bytes += chunk.len() as u64;
            if last_progress.elapsed() >= Duration::from_millis(250) {
                let elapsed = started.elapsed().as_secs_f64();
                let speed_bps = if elapsed > 0.0 {
                    downloaded_bytes as f64 / elapsed
                } else {
                    0.0
                };
                let percent = if MODEL_SIZE_BYTES > 0 {
                    (downloaded_bytes as f64 / MODEL_SIZE_BYTES as f64 * 100.0).min(100.0)
                } else {
                    0.0
                };
                let _ = task.sender.send(json!({
                    "type": "progress",
                    "filename": filename,
                    "file_index": file_index,
                    "file_downloaded_bytes": file_downloaded,
                    "file_total_bytes": file_total,
                    "downloaded_bytes": downloaded_bytes,
                    "total_bytes": MODEL_SIZE_BYTES,
                    "percent": percent,
                    "speed_bps": speed_bps,
                    "elapsed_seconds": elapsed
                }));
                last_progress = Instant::now();
            }
        }
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&temporary, &destination).await?;
    }

    if task.token.is_cancelled() {
        let _ = task.sender.send(json!({ "type": "cancelled" }));
        return Ok(());
    }

    state.ensure_loaded().await?;
    let _ = task.sender.send(json!({
        "type": "complete",
        "model": MODEL_NAME,
        "optimal_batch_size": 1,
        "message": format!("Model {MODEL_NAME} downloaded and loaded successfully")
    }));
    Ok(())
}
