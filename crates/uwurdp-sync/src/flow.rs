//! What is left of UwUSync on a device that still has a pairing: signing in
//! again, so the move to UwULock can read everything the server holds, and the
//! account key the vault may need. UwUSync is discontinued; new accounts,
//! joining and pairing are gone.
//!
//! What the operating system does for us is passed in as a closure, the way
//! the store already takes it: this crate does not know DPAPI exists.

use crate::engine::TransportError;
use crate::http::Server;
use uwurdp_store::{Store, StoreError};
use uwurdp_vault::AccountKey;

#[derive(Debug, thiserror::Error)]
pub enum FlowError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("this device is not paired with a server")]
    NotPaired,
}

type Result<T> = std::result::Result<T, FlowError>;

/// A server this device is already paired with, ready to sync: the address and
/// fingerprint from the store, the identity from what the operating system
/// kept.
pub fn reconnect(
    store: &Store,
    unprotect: impl Fn(&[u8]) -> std::io::Result<zeroize::Zeroizing<Vec<u8>>>,
) -> Result<Server> {
    let state = store.sync_state()?;
    let (Some(url), Some(account_id), Some(device_id)) =
        (state.server_url, state.account_id, state.device_id)
    else {
        return Err(FlowError::NotPaired);
    };
    let keys = store
        .enrolment_keys(unprotect)?
        .ok_or(FlowError::NotPaired)?;
    let server = Server::connect(&url, state.tls_fingerprint.as_deref())?.as_device(
        account_id,
        device_id,
        &keys.device_key,
    );
    server.sign_in()?;
    Ok(server)
}

/// The account key this device kept, for unlocking the vault without asking
/// for the kit.
pub fn account_key(
    store: &Store,
    unprotect: impl Fn(&[u8]) -> std::io::Result<zeroize::Zeroizing<Vec<u8>>>,
) -> Result<Option<AccountKey>> {
    Ok(store
        .enrolment_keys(unprotect)?
        .and_then(|keys| keys.account_key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_that_is_not_paired_says_so_instead_of_reaching_for_a_server() {
        let store = Store::open_in_memory().unwrap();
        let unprotect = |bytes: &[u8]| Ok(zeroize::Zeroizing::new(bytes.to_vec()));

        assert!(matches!(
            reconnect(&store, unprotect),
            Err(FlowError::NotPaired)
        ));
        assert!(matches!(account_key(&store, unprotect), Ok(None)));
    }
}
