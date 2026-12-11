//! Where hub tokens come from. Platform specifics stay in this module.
//!
//! A token is never printed, logged or written to disk by this program.

use std::fmt;

/// A hub bearer token. `Debug` does not show it.
#[derive(Clone)]
pub struct Token(String);

impl Token {
    /// Accepts printable ASCII without spaces only, so a token can never smuggle a line
    /// break into an HTTP header.
    pub fn new(value: &str) -> Result<Self, String> {
        let value = value.trim();
        if value.is_empty() {
            return Err("token is empty".to_string());
        }
        if !value.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("token has characters that are not allowed".to_string());
        }
        Ok(Token(value.to_string()))
    }

    /// The token itself, for the `Authorization` header only.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<hidden>)")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenSource {
    /// Windows Credential Manager, generic credential with this target name.
    CredMan(String),
    /// Environment variable with this name.
    Env(String),
    /// A file that holds only the token (for the hub itself, where there is no keyring).
    File(std::path::PathBuf),
}

/// The source used when none is configured: `HARMONY_TOKEN` if set, else on Windows the
/// generic credential `harmony-ng/<host>`.
pub fn default_source(host: &str) -> TokenSource {
    if cfg!(not(windows)) || std::env::var_os("HARMONY_TOKEN").is_some() {
        TokenSource::Env("HARMONY_TOKEN".to_string())
    } else {
        TokenSource::CredMan(format!("harmony-ng/{host}"))
    }
}

/// Errors name the source, never the value.
pub fn load(source: &TokenSource) -> Result<Token, String> {
    match source {
        TokenSource::Env(name) => {
            let value = std::env::var(name)
                .map_err(|_| format!("environment variable {name} is not set"))?;
            Token::new(&value).map_err(|e| format!("environment variable {name}: {e}"))
        }
        TokenSource::File(path) => {
            let value = std::fs::read_to_string(path)
                .map_err(|e| format!("token file {}: {e}", path.display()))?;
            Token::new(&value).map_err(|e| format!("token file {}: {e}", path.display()))
        }
        TokenSource::CredMan(target) => {
            let blob = credman::read(target)?;
            let text =
                decode_blob(&blob).ok_or_else(|| format!("credential {target}: not text"))?;
            Token::new(&text).map_err(|e| format!("credential {target}: {e}"))
        }
    }
}

/// Credential Manager stores a password as UTF-16 when it was saved by `cmdkey` or
/// PowerShell, and as raw bytes when a program stored UTF-8. Accept both.
fn decode_blob(blob: &[u8]) -> Option<String> {
    let looks_utf16 = blob.len() >= 2
        && blob.len().is_multiple_of(2)
        && blob.iter().skip(1).step_by(2).all(|&b| b == 0);
    if looks_utf16 {
        let units: Vec<u16> = blob
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16(&units).ok()
    } else {
        String::from_utf8(blob.to_vec()).ok()
    }
}

#[cfg(windows)]
mod credman {
    use windows_sys::Win32::Security::Credentials::{
        CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW,
    };

    pub fn read(target: &str) -> Result<Vec<u8>, String> {
        let wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated and outlives the call; `cred` receives a buffer
        // that we free with CredFree below.
        let ok = unsafe { CredReadW(wide.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) };
        if ok == 0 || cred.is_null() {
            return Err(format!(
                "credential {target} not found in Windows Credential Manager"
            ));
        }
        // SAFETY: on success `cred` points to a CREDENTIALW whose blob pointer and size
        // describe readable memory until CredFree.
        let blob = unsafe {
            let c = &*cred;
            let blob = if c.CredentialBlob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
            };
            CredFree(cred.cast());
            blob
        };
        Ok(blob)
    }
}

#[cfg(not(windows))]
mod credman {
    pub fn read(_target: &str) -> Result<Vec<u8>, String> {
        Err(
            "Windows Credential Manager is only available on Windows; use an environment variable"
                .to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_hidden_in_debug_output() {
        let token = Token::new(" pat_abc123\r\n").unwrap();
        assert_eq!(token.expose(), "pat_abc123");
        assert!(!format!("{token:?}").contains("abc123"));
    }

    #[test]
    fn token_rejects_header_injection() {
        assert!(Token::new("pat_a\r\nX-Evil: 1").is_err());
        assert!(Token::new("pat a").is_err());
        assert!(Token::new("  ").is_err());
    }

    #[test]
    fn decodes_utf16_and_utf8_blobs() {
        let utf16: Vec<u8> = "pat_1f".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode_blob(&utf16).as_deref(), Some("pat_1f"));
        assert_eq!(decode_blob(b"pat_1f").as_deref(), Some("pat_1f"));
        assert_eq!(decode_blob(&[0xFF, 0xFE, 0xFD]), None);
    }

    #[test]
    fn env_source_reports_the_name_not_the_value() {
        let err = load(&TokenSource::Env("HARMONY_MATTER_TEST_UNSET".into())).unwrap_err();
        assert!(err.contains("HARMONY_MATTER_TEST_UNSET"));
    }
}
