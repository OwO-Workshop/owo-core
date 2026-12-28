// SPDX-License-Identifier: Apache-2.0

//! Async `PrinterBackend` trait boundary for LAN-only 3D printer protocol adapters.

use std::fs::File;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::core::domain::{
    CameraFrame, PrinterCommand, PrinterTelemetry, UploadTarget, UploadedProjectFile,
};
use crate::core::error::PrintError;
use crate::shm_camera::{ShmCameraWriter, pump_camera_stream_to_shm};

/// Thread-safe byte-progress callback `(bytes_sent, total_bytes)` for 3MF uploads.
pub type ProgressCallback = Box<dyn Fn(u64, u64) + Send + Sync>;

/// Bounded async channel delivering local bed camera frames.
pub type CameraFrameStream = mpsc::Receiver<Result<CameraFrame, PrintError>>;

/// Stoppable live camera session that writes frames into a [`ShmCameraWriter`].
///
/// Dropping or calling [`Self::stop`] cancels the session, drops the upstream frame
/// receiver (RTSPS `TEARDOWN` / decoder shutdown), and aborts the join task.
pub struct CameraShmSession {
    /// Signals the session task to stop pumping or holding the camera stream.
    stop_tx: watch::Sender<bool>,
    /// Join handle for the pump/hold task; taken on [`Self::stop`].
    task: Option<JoinHandle<()>>,
}

impl CameraShmSession {
    /// Pumps channel-delivered frames into `writer` until cancel, EOF, or a stream error.
    #[must_use]
    pub fn pump_channel_frames(frames: CameraFrameStream, writer: Arc<ShmCameraWriter>) -> Self {
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            if let Err(err) = pump_camera_stream_to_shm(frames, writer, stop_rx).await {
                eprintln!("owo-printd: camera SHM pump ended: {err}");
            }
        });
        Self {
            stop_tx,
            task: Some(task),
        }
    }

    /// Holds a direct-SHM producer stream without a second SHM pump loop.
    ///
    /// The producer writes RGBA8 frames into `ShmCameraWriter` itself. This session
    /// drains the channel only for explicit error/EOF signaling and drops the receiver
    /// on stop so the upstream RTSPS/decoder task tears down.
    #[must_use]
    pub fn hold_direct_shm_stream(mut frames: CameraFrameStream) -> Self {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    item = frames.recv() => {
                        match item {
                            None => break,
                            Some(Err(err)) => {
                                eprintln!("owo-printd: direct SHM camera session ended: {err}");
                                break;
                            }
                            Some(Ok(_)) => {}
                        }
                    }
                }
            }
            drop(frames);
        });
        Self {
            stop_tx,
            task: Some(task),
        }
    }

    /// Returns `true` when the session task has finished.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Cancels the session and drops the upstream camera receiver.
    pub fn stop(&mut self) {
        let _ = self.stop_tx.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for CameraShmSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Protocol-agnostic async interface to a local LAN 3D printer.
#[async_trait]
pub trait PrinterBackend: Send + Sync {
    /// Establishes the local LAN connection (after passing `LanGuard`).
    async fn connect(&self) -> Result<(), PrintError>;

    /// Cleanly tears down the local LAN connection.
    async fn disconnect(&self) -> Result<(), PrintError>;

    /// Returns a watch receiver yielding the latest normalized telemetry snapshot.
    fn telemetry_receiver(&self) -> watch::Receiver<Option<PrinterTelemetry>>;

    /// Dispatches a typed command to the printer.
    async fn send_command(&self, cmd: PrinterCommand) -> Result<(), PrintError>;

    /// Uploads an open `.gcode.3mf` handle to the printer with byte progress reporting.
    async fn upload_3mf(
        &self,
        file: File,
        target: UploadTarget,
        plate_index: u32,
        on_progress: ProgressCallback,
    ) -> Result<UploadedProjectFile, PrintError>;

    /// Starts streaming local camera frames over a bounded channel.
    async fn start_camera_stream(&self) -> Result<CameraFrameStream, PrintError>;

    /// Starts a stoppable camera session that writes frames into `writer`.
    ///
    /// The default implementation bridges [`Self::start_camera_stream`] through
    /// [`pump_camera_stream_to_shm`]. Direct-SHM backends override this to write
    /// decoded frames into `writer` without a second pump loop.
    async fn start_camera_shm_stream(
        &self,
        writer: Arc<ShmCameraWriter>,
    ) -> Result<CameraShmSession, PrintError> {
        let frames = self.start_camera_stream().await?;
        Ok(CameraShmSession::pump_channel_frames(frames, writer))
    }

    /// Names of printable `.3mf` / `.gcode.3mf` files on printer storage, sorted.
    async fn list_files(&self) -> Result<Vec<String>, PrintError> {
        Err(PrintError::ProtocolError(
            "this printer backend cannot list files".to_owned(),
        ))
    }
}
