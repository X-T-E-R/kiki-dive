//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/security/vnc_auth.rs`.
//!
//! Security type 2, classic VNC authentication (DES challenge/response).
//!
//! The server sends a 16-byte challenge. The client builds a DES key from the
//! password (truncated to 8 bytes, zero-padded), encrypts both halves of the
//! challenge independently in ECB mode, and returns the 16 bytes. AT&T's
//! original implementation consumed key bits LSB-first, so every key byte's
//! bit order is reversed before it reaches the DES cipher.

use cipher::{BlockCipherEncrypt, KeyInit};
use des::Des;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

use crate::rfb::vnc_core::error::{Result, VncError};

/// Legacy DES auth uses at most 8 password bytes.
pub const MAX_PASSWORD_BYTES: usize = 8;

const CHALLENGE_LEN: usize = 16;

/// Reverse the bit order within a byte (`0b0000_0001` -> `0b1000_0000`).
#[inline]
pub fn mirror_byte(b: u8) -> u8 {
    b.reverse_bits()
}

/// Build the 8-byte DES key a VNC server expects from a password.
///
/// Truncates to 8 bytes, zero-pads, and mirrors every byte.
pub fn des_key_from_password(password: &str) -> Zeroizing<[u8; 8]> {
    let bytes = password.as_bytes();
    let mut key = Zeroizing::new([0u8; 8]);
    for (i, slot) in key.iter_mut().enumerate() {
        *slot = mirror_byte(bytes.get(i).copied().unwrap_or(0));
    }
    key
}

/// Encrypt one 8-byte block with DES-ECB under an already-mirrored key.
fn des_ecb_block(key: &[u8; 8], block: &mut [u8; 8]) -> Result<()> {
    let cipher = Des::new_from_slice(key)
        .map_err(|_| VncError::Protocol("invalid DES key length".into()))?;
    cipher.encrypt_block(block.into());
    Ok(())
}

/// The full VNC-auth response: both halves of the challenge, encrypted
/// independently under the same key.
pub fn respond_to_challenge(
    password: &str,
    challenge: &[u8; CHALLENGE_LEN],
) -> Result<Zeroizing<[u8; CHALLENGE_LEN]>> {
    let key = des_key_from_password(password);
    let mut response = Zeroizing::new(*challenge);
    for chunk in response.as_chunks_mut::<8>().0.iter_mut() {
        let mut block = Zeroizing::new([0u8; 8]);
        block.copy_from_slice(chunk);
        des_ecb_block(&key, &mut block)?;
        chunk.copy_from_slice(&*block);
    }
    Ok(response)
}

/// Complete the classic VNC authentication exchange over an already
/// negotiated stream: read the 16-byte challenge, write the 16-byte response.
pub async fn vnc_auth_exchange<S>(stream: &mut S, password: &str) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut challenge = [0u8; CHALLENGE_LEN];
    stream
        .read_exact(&mut challenge)
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                VncError::ConnectionClosed
            } else {
                VncError::Io(e)
            }
        })?;
    let challenge = Zeroizing::new(challenge);
    let response = respond_to_challenge(password, &challenge)?;
    stream.write_all(&*response).await?;
    stream.flush().await?;
    Ok(())
}
