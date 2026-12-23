//! Windows WASAPI output-endpoint loopback capture helper.
//!
//! Ported from `freefall/src/bin/freefall-rtc/audio.rs:459-490,530-579,700-717`:
//! - Opens a CPAL input stream on a Windows output endpoint (WASAPI loopback).
//! - Silent desktop audio may pause loopback callbacks indefinitely, so the
//!   stall timeout is 86,400 s instead of a 2 s microphone stall timeout.
//! - Explicit device selection fails closed on missing device instead of
//!   silently switching endpoints.

use std::sync::Arc;
use std::time::Duration;

use cpal::{
    Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, StreamTrait},
};
use futures::stream::BoxStream;
use tokio::sync::mpsc;

use super::{
    AudioDeviceDirection, AudioError, AudioTap, CAPTURE_SAMPLES, Pcm, QUEUE_DEPTH,
    TAP_MIC_RATE_HZ, capture_stream, native::resolve_cpal_device, rate::Converter,
};
use crate::recording::audio::timestamp_ns;

/// Silent desktop audio may pause WASAPI loopback callbacks indefinitely.
pub const LOOPBACK_SILENT_STALL_TIMEOUT: Duration = Duration::from_secs(86_400);

fn resolve_output_device(device_id: Option<&str>) -> Result<Device, AudioError> {
    resolve_cpal_device(AudioDeviceDirection::Output, device_id)
        .map_err(|e| AudioError::Unavailable(e.to_string()))
}

fn build_loopback_stream<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    tx: mpsc::Sender<Result<Pcm, AudioError>>,
    err_tx: mpsc::Sender<cpal::Error>,
    tap: Option<Arc<AudioTap>>,
) -> Result<Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let mut resample = Converter::new(config.sample_rate, TAP_MIC_RATE_HZ);
    let mut packet: Vec<i16> = Vec::with_capacity(CAPTURE_SAMPLES);
    let channels = usize::from(config.channels.max(1));
    device.build_input_stream(
        config,
        move |data: &[T], info: &cpal::InputCallbackInfo| {
            let observer = tap.as_ref().filter(|t| t.is_active());
            let mut start_ns = observer.map_or(0, |_| {
                let time = info.timestamp();
                let latency = time.callback.duration_since(time.capture);
                timestamp_ns().saturating_sub(latency.as_nanos() as u64 + packet.len() as u64 * 62_500)
            });
            for frame in data.chunks_exact(channels) {
                let mono = frame.iter().map(|&s| f32::from_sample(s)).sum::<f32>() / channels as f32;
                resample.push(mono, |sample| {
                    packet.push(i16::from_sample(sample));
                    if packet.len() == CAPTURE_SAMPLES {
                        let complete =
                            std::mem::replace(&mut packet, Vec::with_capacity(CAPTURE_SAMPLES));
                        if let Some(t) = observer {
                            t.try_push_system_loopback(start_ns, &complete);
                            start_ns += 20_000_000;
                        }
                        let _ = tx.try_send(Ok(complete));
                    }
                });
            }
        },
        move |err| {
            if err.kind() != cpal::ErrorKind::Xrun {
                let _ = err_tx.try_send(err);
            }
        },
        None,
    )
}

/// Capture Windows system audio loopback from the specified (or default) output
/// endpoint as 16 kHz mono 20 ms PCM packets (320 samples/frame).
pub fn capture_system_loopback_16k(
    device_id: Option<String>,
    tap: Option<Arc<AudioTap>>,
) -> BoxStream<'static, Result<Pcm, AudioError>> {
    let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
    tokio::spawn(async move {
        let (err_tx, mut err_rx) = mpsc::channel(2);
        let tx_bg = tx.clone();
        let open_res = tokio::task::spawn_blocking(move || {
            let device = resolve_output_device(device_id.as_deref())?;
            let supported = device
                .default_output_config()
                .map_err(|e| AudioError::Unavailable(e.to_string()))?;
            let config = supported.config();
            let stream = match supported.sample_format() {
                SampleFormat::F32 => {
                    build_loopback_stream::<f32>(&device, config, tx_bg, err_tx, tap)
                }
                SampleFormat::F64 => {
                    build_loopback_stream::<f64>(&device, config, tx_bg, err_tx, tap)
                }
                SampleFormat::I16 => {
                    build_loopback_stream::<i16>(&device, config, tx_bg, err_tx, tap)
                }
                SampleFormat::I24 => {
                    build_loopback_stream::<cpal::I24>(&device, config, tx_bg, err_tx, tap)
                }
                SampleFormat::I32 => {
                    build_loopback_stream::<i32>(&device, config, tx_bg, err_tx, tap)
                }
                SampleFormat::U16 => {
                    build_loopback_stream::<u16>(&device, config, tx_bg, err_tx, tap)
                }
                other => {
                    return Err(AudioError::Unavailable(format!(
                        "Unsupported loopback sample format: {other}"
                    )));
                }
            }
            .map_err(|e| AudioError::Capture(e.to_string()))?;
            stream.play().map_err(|e| AudioError::Capture(e.to_string()))?;
            Ok(stream)
        })
        .await;

        match open_res {
            Ok(Ok(_stream)) => {
                // Keep stream alive until consumer drops or hardware error arrives.
                tokio::select! {
                    _ = tx.closed() => {}
                    Some(err) = err_rx.recv() => {
                        let _ = tx.send(Err(AudioError::Capture(err.to_string()))).await;
                    }
                    _ = tokio::time::sleep(LOOPBACK_SILENT_STALL_TIMEOUT) => {}
                }
            }
            Ok(Err(err)) => {
                let _ = tx.send(Err(err)).await;
            }
            Err(join_err) => {
                let _ = tx
                    .send(Err(AudioError::Capture(join_err.to_string())))
                    .await;
            }
        }
    });
    capture_stream(rx)
}
