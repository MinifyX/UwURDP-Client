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

    /// A device still paired with UwUSync signs in with the key it kept, and
    /// the token opens the device list — the move reads through exactly this.
    #[test]
    fn a_paired_device_signs_in_with_the_key_it_kept() {
        use base64::Engine;
        use ed25519_dalek::{Signature, SigningKey, Verifier};
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let (account_id, device_id) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let seed = [7u8; 32];
        let public = SigningKey::from_bytes(&seed).verifying_key();
        let fake = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", fake.server_addr().to_ip().unwrap());
        let serve = std::thread::spawn(move || {
            let challenge = [42u8; 32];
            let answer = |request: tiny_http::Request, status: u16, body: serde_json::Value| {
                request
                    .respond(
                        tiny_http::Response::from_string(body.to_string())
                            .with_status_code(status)
                            .with_header(
                                "content-type: application/json"
                                    .parse::<tiny_http::Header>()
                                    .unwrap(),
                            ),
                    )
                    .unwrap();
            };
            let request = fake.recv().unwrap();
            assert_eq!(request.url(), "/v1/session/challenge");
            answer(
                request,
                200,
                serde_json::json!({ "challenge": b64.encode(challenge) }),
            );

            let mut request = fake.recv().unwrap();
            assert_eq!(request.url(), "/v1/session");
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            let signature = b64.decode(body["signature"].as_str().unwrap()).unwrap();
            let material = uwurdp_proto::api::session_material(account_id, device_id, &challenge);
            let signed = public
                .verify(&material, &Signature::from_slice(&signature).unwrap())
                .is_ok();
            answer(
                request,
                if signed { 200 } else { 401 },
                serde_json::json!({ "accountId": account_id, "token": "t0k", "expiresMs": u64::MAX }),
            );

            let request = fake.recv().unwrap();
            assert_eq!(request.url(), "/v1/devices");
            let bearer = request
                .headers()
                .iter()
                .any(|h| h.field.equiv("authorization") && h.value.as_str() == "Bearer t0k");
            answer(
                request,
                if bearer { 200 } else { 401 },
                serde_json::json!([]),
            );
        });

        let store = Store::open_in_memory().unwrap();
        let kept = AccountKey::generate();
        let enrolment = uwurdp_store::Enrolment {
            server_url: url,
            account_id,
            device_id,
            tls_fingerprint: None,
        };
        store
            .save_enrolment(&enrolment, &seed, Some(&kept), |bytes| Ok(bytes.to_vec()))
            .unwrap();
        let unprotect = |bytes: &[u8]| Ok(zeroize::Zeroizing::new(bytes.to_vec()));

        let server = reconnect(&store, unprotect).unwrap();
        assert!(server.devices().unwrap().is_empty());
        serve.join().unwrap();
        assert_eq!(
            account_key(&store, unprotect).unwrap().unwrap().as_bytes(),
            kept.as_bytes()
        );
    }
}
