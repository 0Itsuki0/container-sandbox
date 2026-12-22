//! Each service's `Credential` per sandbox, in the macOS Keychain, between launches.

use anyhow::Result;
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};

use super::{Credential, ServiceAuth};

const KEYCHAIN_SERVICE: &str = "container-sandbox";
/// `errSecItemNotFound`.
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

/// The account of `service`'s credential in `sandbox_name`.
pub(crate) fn account(sandbox_name: &str, service: &str) -> String {
    format!("{sandbox_name}/{service}")
}

pub(crate) fn load(account: &str) -> Result<Option<Credential>> {
    match get_generic_password(KEYCHAIN_SERVICE, account) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn save(account: &str, cred: &Credential) -> Result<()> {
    set_generic_password(KEYCHAIN_SERVICE, account, &serde_json::to_vec(cred)?)?;
    Ok(())
}

fn delete(account: &str) -> Result<()> {
    match delete_generic_password(KEYCHAIN_SERVICE, account) {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Delete `auth`'s credential kept for `sandbox_name`.
pub(crate) fn delete_credential(sandbox_name: &str, auth: &dyn ServiceAuth) -> Result<()> {
    delete(&account(sandbox_name, auth.service()))
}
