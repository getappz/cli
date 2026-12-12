use super::{Result, engine, obscura_client::Client};
use crate::serve::attachments::MAX_FILE_BYTES;
use base64::{Engine, engine::general_purpose::STANDARD};
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams,
};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command, sync::oneshot, task::JoinHandle};
use uuid::Uuid;

const FRAME_RATE: u32 = 10;
const ENCODE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn encoder_path() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|executable| executable.is_file())
}

pub(super) struct Recording {
    started_at: String,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<Result<tempfile::TempDir>>,
}

fn timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn frame(client: &mut Client) -> Result<Vec<u8>> {
    let screenshot = tokio::time::timeout(
        Duration::from_secs(2),
        client.execute(
            CaptureScreenshotParams::builder()
                .format(CaptureScreenshotFormat::Jpeg)
                .quality(65)
                .capture_beyond_viewport(false)
                .build(),
        ),
    )
    .await??;
    Ok(STANDARD.decode(AsRef::<str>::as_ref(&screenshot.data))?)
}

impl Recording {
    pub(super) async fn start(mut client: Client, directory: &Path) -> Result<Self> {
        if !client.dialog().1.is_null() {
            return Err(engine::DIALOG_PENDING.into());
        }
        let encoder_path = encoder_path().ok_or("Preview recording requires FFmpeg on PATH.")?;
        let mut captured = frame(&mut client).await?;
        tokio::fs::create_dir_all(directory).await?;
        let temp = tempfile::tempdir_in(directory)?;
        let mut command = Command::new(encoder_path);
        command
            .args(["-hide_banner", "-loglevel", "error", "-f", "image2pipe",
                "-framerate", &FRAME_RATE.to_string(), "-c:v", "mjpeg", "-i", "pipe:0",
                "-an", "-vf", "scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2",
                "-pix_fmt", "yuv420p", "-c:v", "libvpx", "-deadline", "realtime",
                "-cpu-used", "8", "-threads", "2", "-fs", &(MAX_FILE_BYTES + 1).to_string()])
            .arg(temp.path().join("recording.webm"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut encoder = command.spawn().map_err(|error| {
            format!("Starting the FFmpeg preview recording encoder failed: {error}")
        })?;
        let mut input = encoder
            .stdin
            .take()
            .ok_or("Preview encoder did not open its input.")?;
        tokio::time::timeout(ENCODE_TIMEOUT, input.write_all(&captured)).await??;
        let (stop, mut stopped) = oneshot::channel();
        let started_at = timestamp();
        let task = tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(1) / FRAME_RATE);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticks.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => break,
                    _ = ticks.tick() => {}
                }
                let next = tokio::select! {
                    biased;
                    _ = &mut stopped => break,
                    next = frame(&mut client) => next,
                };
                if let Ok(next) = next {
                    captured = next;
                }
                if tokio::time::timeout(ENCODE_TIMEOUT, input.write_all(&captured))
                    .await?
                    .is_err()
                {
                    break;
                }
            }
            drop(input);
            let status = tokio::time::timeout(ENCODE_TIMEOUT, encoder.wait()).await??;
            if !status.success() {
                return Err("The preview recording encoder failed.".into());
            }
            Ok(temp)
        });
        Ok(Self {
            started_at,
            stop: Some(stop),
            task,
        })
    }

    pub(super) fn status(&self, tab_id: &str) -> Value {
        json!({"tabId":tab_id,"recording":true,"startedAt":self.started_at,
            "maxSizeBytes":MAX_FILE_BYTES})
    }

    pub(super) async fn finish(mut self, tab_id: &str, directory: &Path) -> Result<Value> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let temp =
            tokio::time::timeout(ENCODE_TIMEOUT + ENCODE_TIMEOUT, &mut self.task).await???;
        let staged = temp.path().join("recording.webm");
        let size = tokio::fs::metadata(&staged).await?.len();
        if size > MAX_FILE_BYTES {
            return Err("The recording is larger than the attachment limit.".into());
        }
        if size == 0 {
            return Err("The recording captured no frames.".into());
        }
        let id = format!("pending-{}-webm", Uuid::new_v4());
        let path = directory.join(format!("{id}.webm"));
        tokio::fs::rename(&staged, &path).await?;
        Ok(
            json!({"id":id,"tabId":tab_id,"path":path,"mimeType":"video/webm",
            "sizeBytes":size,"createdAt":timestamp()}),
        )
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.task.abort();
    }
}
