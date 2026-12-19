//! Each service's `RealCredential` per sandbox, in the macOS Keychain, between launches.

use anyhow::Result;
use security_framework::passwords::{get_generic_password, set_generic_password};

use super::RealCredential;

const SERVICE: &str = "container-sandbox";
/// `errSecItemNotFound`.
const NOT_FOUND: i32 = -25300;

pub(crate) fn load(account: &str) -> Result<Option<RealCredential>> {
    match get_generic_password(SERVICE, account) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.code() == NOT_FOUND => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn save(account: &str, cred: &RealCredential) -> Result<()> {
    set_generic_password(SERVICE, account, &serde_json::to_vec(cred)?)?;
    Ok(())
}
