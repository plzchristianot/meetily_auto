//! Where the Google tokens live: the macOS Keychain, and nowhere else.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::oauth::OAuthError;

#[cfg(target_os = "macos")]
const SERVICE: &str = "com.meetily.google-calendar";
#[cfg(target_os = "macos")]
const ACCOUNT: &str = "tokens";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds at which `access_token` stops working.
    pub expires_at: i64,
    pub email: Option<String>,
}

// Redacted so a stray `{:?}` can never leak a token or the email.
impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Tokens(<redacted>)")
    }
}

pub trait TokenStore: Send + Sync {
    fn save(&self, tokens: &Tokens) -> Result<(), OAuthError>;
    fn load(&self) -> Result<Option<Tokens>, OAuthError>;
    fn clear(&self) -> Result<(), OAuthError>;
}

pub struct KeychainStore;

#[cfg(target_os = "macos")]
impl KeychainStore {
    fn entry() -> Result<keyring::Entry, OAuthError> {
        keyring::Entry::new(SERVICE, ACCOUNT).map_err(|_| OAuthError::Storage)
    }
}

#[cfg(target_os = "macos")]
impl TokenStore for KeychainStore {
    fn save(&self, tokens: &Tokens) -> Result<(), OAuthError> {
        let json = serde_json::to_string(tokens).map_err(|_| OAuthError::Storage)?;
        Self::entry()?
            .set_password(&json)
            .map_err(|_| OAuthError::Storage)
    }

    fn load(&self) -> Result<Option<Tokens>, OAuthError> {
        match Self::entry()?.get_password() {
            // An unreadable entry counts as signed out; reconnecting overwrites it.
            Ok(json) => Ok(serde_json::from_str(&json).ok()),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(OAuthError::Storage),
        }
    }

    fn clear(&self) -> Result<(), OAuthError> {
        match Self::entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(OAuthError::Storage),
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl TokenStore for KeychainStore {
    fn save(&self, _tokens: &Tokens) -> Result<(), OAuthError> {
        Err(OAuthError::Storage)
    }

    fn load(&self) -> Result<Option<Tokens>, OAuthError> {
        Ok(None)
    }

    fn clear(&self) -> Result<(), OAuthError> {
        Ok(())
    }
}

/// In-memory stand-in so tests never touch the real Keychain.
#[cfg(test)]
#[derive(Default)]
pub struct MemoryStore(pub std::sync::Mutex<Option<Tokens>>);

#[cfg(test)]
impl TokenStore for MemoryStore {
    fn save(&self, tokens: &Tokens) -> Result<(), OAuthError> {
        *self.0.lock().unwrap() = Some(tokens.clone());
        Ok(())
    }

    fn load(&self) -> Result<Option<Tokens>, OAuthError> {
        Ok(self.0.lock().unwrap().clone())
    }

    fn clear(&self) -> Result<(), OAuthError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}
