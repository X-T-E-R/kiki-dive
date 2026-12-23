//! Smart Turn sidecar. Raw little-endian 16 kHz mono PCM16 in, JSON probability out.
use crate::models::brain::transport::Transport;

pub(in crate::models) const WINDOW: usize = 8 * 16_000;

pub(in crate::models) fn payload(previous: &[i16], current: &[i16]) -> Vec<u8> {
    let mut bytes = vec![0; WINDOW * 2];
    for (dest, sample) in bytes
        .as_mut_slice()
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .rev()
        .zip(previous.iter().chain(current).rev())
    {
        *dest = sample.to_le_bytes();
    }
    bytes
}

#[derive(serde::Deserialize)]
struct Prediction {
    probability: f32,
}

pub(in crate::models) async fn probability(http: &Transport, audio: Vec<u8>) -> Option<f32> {
    let response = http
        .post("")
        .header("content-type", "application/octet-stream")
        .body(audio)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let p = response.json::<Prediction>().await.ok()?.probability;
    (0.0..=1.0).contains(&p).then_some(p)
}
