//! Settings → Sync: the thread that keeps this device in step through
//! UwULock (see [`crate::lock`], which adds signing in, the realtime channel
//! and the move). UwUSync is discontinued: a device still paired with it
//! keeps syncing there until it moves, and can still leave.
//!
//! What this layer adds is the operating system's seal (see
//! [`crate::device`]), the worker thread, and the words the page shows.
//!
//! The worker is a plain thread, because the transport is blocking and must
//! not share a thread with the terminals' runtime. It wakes every few seconds,
//! pushes when something is waiting, pulls once a minute, and at once when the
//! page asks. It never runs while the vault is locked: a pass needs the key to
//! seal and to open, and the lock is not the sync's to lift.

use crate::{err, AppState, CommandResult};
use parking_lot::{Condvar, Mutex};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};
use uuid::Uuid;
use uwurdp_store::{Store, StoreError, VaultStatus, Withheld};
use uwurdp_sync::flow::{self, FlowError};
use uwurdp_sync::lock::{Difference, Lock, LockError};
use uwurdp_sync::{Server, SyncError, SyncReport, TransportError};
use zeroize::Zeroizing;

/// How often the worker looks whether something waits to be pushed.
const TICK: Duration = Duration::from_secs(5);
/// How often it pulls when nothing happens here.
const PULL_EVERY: Duration = Duration::from_secs(60);
/// After a failed pass, how long before the next try.
const BACKOFF: Duration = Duration::from_secs(30);
/// While UwULock has app sync switched off, how long before it looks again —
/// quietly, since nothing is wrong here.
const SWITCHED_OFF_WAIT: Duration = Duration::from_secs(5 * 60);
/// With UwULock's realtime channel open, how much longer a pull waits: the
/// channel says when something changed, and this only covers a message that
/// got lost.
const QUIET_PULL: Duration = Duration::from_secs(14 * 60);

/// What the page is told when something went wrong. `kind` is what it acts
/// on; `message` is for showing.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum SyncFailure {
    /// The vault has to be opened first.
    VaultLocked,
    /// The master password (or the recovery code with it) is wrong.
    PasswordWrong,
    /// The server couldn't be reached.
    Unreachable {
        message: String,
    },
    /// The server said no, and why.
    Refused {
        message: String,
    },
    Error {
        message: String,
    },
    /// UwULock: the session ended, and only the master password brings it
    /// back.
    SignIn,
    /// UwULock: the server has app sync switched off. The session stays;
    /// syncing waits until an admin switches it on again.
    SwitchedOff,
    /// UwULock refused the email, the master password or the code, in its
    /// own words.
    LoginRefused {
        message: String,
    },
    /// UwULock: the account's key for UwU apps no longer opens (an official
    /// client replaced the key pair). Starting over is the web vault's.
    KeysLost,
    /// UwULock: the account never finished registration.
    NoKeyPair,
    /// UwULock asks for a cheaper key derivation than this account's last
    /// sign-in used. Nothing was sent.
    WeakerKdf {
        message: String,
    },
    /// UwULock lists a space this device left for a newer one, as a server
    /// rolling a rekey back would. Nothing was taken.
    SpaceLeft,
    /// The copy on UwULock is not what UwUSync holds. Nothing switched.
    MoveCheck {
        differences: Vec<Difference>,
    },
}

impl SyncFailure {
    pub(crate) fn error(message: impl std::fmt::Display) -> Self {
        Self::Error {
            message: message.to_string(),
        }
    }
}

impl From<StoreError> for SyncFailure {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::VaultLocked => Self::VaultLocked,
            StoreError::Vault(_) => Self::PasswordWrong,
            other => Self::error(other),
        }
    }
}

impl From<TransportError> for SyncFailure {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::Unreachable(message) => Self::Unreachable { message },
            TransportError::Refused(message) => Self::Refused { message },
            TransportError::SignIn(_) => Self::SignIn,
            TransportError::SwitchedOff => Self::SwitchedOff,
        }
    }
}

impl From<LockError> for SyncFailure {
    fn from(error: LockError) -> Self {
        match error {
            LockError::Transport(error) => error.into(),
            LockError::WrongPassword(message) => Self::LoginRefused { message },
            LockError::KeysLost => Self::KeysLost,
            LockError::NoKeyPair => Self::NoKeyPair,
            LockError::Store(error) => error.into(),
            LockError::VaultLocked => Self::VaultLocked,
            LockError::MoveCheck(differences) => Self::MoveCheck { differences },
            LockError::Crypto(message) => Self::Error { message },
            LockError::WeakerKdf(message) => Self::WeakerKdf { message },
            LockError::SpaceLeft(_) => Self::SpaceLeft,
        }
    }
}

impl From<FlowError> for SyncFailure {
    fn from(error: FlowError) -> Self {
        match error {
            FlowError::Transport(error) => error.into(),
            FlowError::Store(error) => error.into(),
            FlowError::NotPaired => Self::error("this device is not paired with a server"),
        }
    }
}

impl From<SyncError> for SyncFailure {
    fn from(error: SyncError) -> Self {
        match error {
            SyncError::VaultLocked => Self::VaultLocked,
            SyncError::Transport(error) => error.into(),
            other => Self::error(other),
        }
    }
}

type SyncResult<T> = Result<T, SyncFailure>;

/// What the last pass did, for the status line.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LastPass {
    at_ms: u64,
    report: Option<SyncReport>,
    /// Why it failed, in the server's or the network's words.
    error: Option<String>,
}

/// The worker's side, shared with the commands.
#[derive(Default)]
pub(crate) struct Sync {
    /// A signed-in server, kept between passes. Dropped on any failure, so the
    /// next pass connects afresh.
    pub(crate) server: Mutex<Option<Arc<Server>>>,
    /// The same for UwULock. Kept on failures other than a session that
    /// ended: its refresh token must not be used twice.
    pub(crate) lock: Mutex<Option<Arc<Lock>>>,
    /// The realtime channel to UwULock is open.
    pub(crate) live: AtomicBool,
    /// UwULock refused the realtime channel; polling until the next sign-in.
    pub(crate) live_refused: AtomicBool,
    /// UwULock has app sync switched off: the last pass was told so.
    pub(crate) switched_off: AtomicBool,
    /// The UwUSync server this device just moved away from, and its id
    /// there: to remove it there, if the person wants.
    pub(crate) left_behind: Mutex<Option<(Arc<Server>, Uuid)>>,
    pub(crate) last: Mutex<Option<LastPass>>,
    pub(crate) running: AtomicBool,
    /// The last pass found the server keeping records back, and the window
    /// has been told.
    alarmed: AtomicBool,
    /// The page asked for a pass now.
    wake: Mutex<bool>,
    woken: Condvar,
}

impl Sync {
    pub(crate) fn poke(&self) {
        *self.wake.lock() = true;
        self.woken.notify_one();
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The server this device is paired with, signed in — the cached one, or a
/// fresh connection.
pub(crate) fn server(store: &Store, sync: &Sync) -> SyncResult<Arc<Server>> {
    if let Some(server) = sync.server.lock().clone() {
        return Ok(server);
    }
    let server = Arc::new(flow::reconnect(store, crate::device::unprotect_sync)?);
    *sync.server.lock() = Some(Arc::clone(&server));
    Ok(server)
}

/// One pass, with the outcome written down and told to the page.
pub(crate) fn pass(app: &AppHandle, store: &Arc<Store>, sync: &Sync) -> SyncResult<SyncReport> {
    if sync.running.swap(true, Ordering::SeqCst) {
        return Err(SyncFailure::error("a pass is already running"));
    }
    let on_lock = store.lock_state().map(|s| s.active).unwrap_or(false);
    let outcome = (|| {
        if on_lock {
            let lock = crate::lock::connection(store, sync)?;
            return uwurdp_sync::sync_once(store, lock.as_ref()).map_err(SyncFailure::from);
        }
        let server = server(store, sync)?;
        uwurdp_sync::sync_once(store, server.as_ref()).map_err(SyncFailure::from)
    })();
    sync.running.store(false, Ordering::SeqCst);
    if on_lock && matches!(outcome, Err(SyncFailure::SignIn)) {
        crate::lock::session_ended(store, sync);
    }
    let off = on_lock && matches!(outcome, Err(SyncFailure::SwitchedOff));
    let was_off = sync.switched_off.swap(off, Ordering::SeqCst);
    if was_off && outcome.is_ok() {
        // On again: the realtime channel it refused meanwhile is worth a try.
        sync.live_refused.store(false, Ordering::SeqCst);
    }

    let last = match &outcome {
        // No failure to show: the status says it is switched off.
        Err(SyncFailure::SwitchedOff) => LastPass {
            at_ms: now_ms(),
            report: None,
            error: None,
        },
        Ok(report) => LastPass {
            at_ms: now_ms(),
            report: Some(*report),
            error: None,
        },
        Err(failure) => {
            // A fresh connection next time: the token, the pin, the address
            // may all be what went wrong. (UwULock's connection stays: its
            // tokens are only the server's to end.)
            *sync.server.lock() = None;
            LastPass {
                at_ms: now_ms(),
                report: None,
                error: Some(describe(failure)),
            }
        }
    };
    *sync.last.lock() = Some(last);
    if let Ok(report) = &outcome {
        if report.apply.applied > 0 {
            // Another device changed something: the host list loads again.
            let _ = app.emit("sync:changed", report.apply.applied);
        }
        // Not just a line on the settings page: the window hears of it once,
        // when it begins, whatever it is showing.
        let withheld = report.withheld.any();
        if withheld && !sync.alarmed.swap(true, Ordering::SeqCst) {
            let _ = app.emit("sync:withheld", report.withheld);
        } else if !withheld {
            sync.alarmed.store(false, Ordering::SeqCst);
        }
    }
    let _ = app.emit("sync:status", ());
    outcome
}

pub(crate) fn describe(failure: &SyncFailure) -> String {
    match failure {
        SyncFailure::VaultLocked => "the vault is locked".into(),
        SyncFailure::PasswordWrong => "wrong password".into(),
        SyncFailure::SignIn => "sign in again".into(),
        SyncFailure::SwitchedOff => "this UwULock server has app sync switched off".into(),
        SyncFailure::KeysLost => "the account's key for UwU apps is lost".into(),
        SyncFailure::NoKeyPair => "the account has no key pair".into(),
        SyncFailure::MoveCheck { differences } => {
            format!("the copy differs in {} records", differences.len())
        }
        SyncFailure::WeakerKdf { message } => format!("refused: {message}"),
        SyncFailure::SpaceLeft => "the server lists a space this device left".into(),
        SyncFailure::Unreachable { message }
        | SyncFailure::Refused { message }
        | SyncFailure::LoginRefused { message }
        | SyncFailure::Error { message } => message.clone(),
    }
}

/// Starts the worker, and the thread that listens to UwULock. Both live as
/// long as the app.
pub(crate) fn start(app: &AppHandle) {
    app.manage(Sync::default());
    let worker_app = app.clone();
    std::thread::Builder::new()
        .name("uwurdp-sync".into())
        .spawn(move || worker(worker_app))
        .expect("the sync thread starts");
    crate::lock::start_live(app);
}

fn worker(app: AppHandle) {
    let state = app.state::<AppState>();
    let sync = app.state::<Sync>();
    let store = Arc::clone(&state.store);
    // A first pass shortly after start, so a device that was off for a week
    // catches up without waiting a minute.
    let mut next_pull = Instant::now() + Duration::from_secs(3);
    let mut not_before = Instant::now();
    loop {
        let asked = {
            let mut wake = sync.wake.lock();
            if !*wake {
                sync.woken.wait_for(&mut wake, TICK);
            }
            std::mem::take(&mut *wake)
        };
        let paired = store.sync_state().map(|s| s.paired()).unwrap_or(false);
        let on_lock = store
            .lock_state()
            .map(|s| s.active && s.signed_in)
            .unwrap_or(false);
        let unlocked = matches!(store.vault_status(), Ok(VaultStatus::Unlocked));
        if !(paired || on_lock) || !unlocked {
            continue;
        }
        let now = Instant::now();
        let waiting = store.pending_count().unwrap_or(0) > 0;
        // With UwULock's realtime channel open, a change elsewhere says so
        // itself; the minute's pull is only for when it is not.
        let listening = on_lock && sync.live.load(Ordering::SeqCst);
        let pull_due = now >= next_pull && !(listening && now < next_pull + QUIET_PULL);
        let due = asked || pull_due || (waiting && now >= not_before);
        if !due {
            continue;
        }
        match pass(&app, &store, &sync) {
            Ok(_) => {
                next_pull = Instant::now() + PULL_EVERY;
                not_before = Instant::now();
            }
            Err(SyncFailure::SwitchedOff) => {
                tracing::info!("UwULock has app sync switched off; looking again later");
                next_pull = Instant::now() + SWITCHED_OFF_WAIT;
                not_before = Instant::now() + SWITCHED_OFF_WAIT;
            }
            Err(failure) => {
                tracing::info!(error = %describe(&failure), "sync pass failed");
                next_pull = Instant::now() + BACKOFF;
                not_before = Instant::now() + BACKOFF;
            }
        }
    }
}

/// Run blocking sync work on a worker thread, so the window keeps drawing —
/// Argon2 and SPAKE2 take a moment, and the network takes longer.
pub(crate) async fn blocking<T: Send + 'static>(
    app: &AppHandle,
    work: impl FnOnce(&AppHandle, &Arc<Store>, &Sync) -> SyncResult<T> + Send + 'static,
) -> SyncResult<T> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let sync = app.state::<Sync>();
        let store = Arc::clone(&state.store);
        work(&app, &store, &sync)
    })
    .await
    .map_err(SyncFailure::error)?
}

// ── What the page shows ────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncStatus {
    paired: bool,
    server_url: Option<String>,
    /// The pinned certificate, `SHA256:…`, to compare with what the server prints.
    tls_fingerprint: Option<String>,
    device_id: Option<Uuid>,
    paired_ms: Option<u64>,
    last_sync_ms: Option<u64>,
    last: Option<LastPass>,
    /// Changes on this device the server hasn't taken yet.
    pending: usize,
    running: bool,
    vault: VaultStatus,
    /// What the last complete check found the server keeping back — kept
    /// across restarts, so it shows before the first pass has run.
    withheld: Withheld,
    /// `none`, `uwusync` or `uwulock`.
    backend: &'static str,
    lock: crate::lock::LockStatus,
}

#[tauri::command]
pub(crate) fn sync_status(
    state: State<'_, AppState>,
    sync: State<'_, Sync>,
) -> CommandResult<SyncStatus> {
    let store = &state.store;
    let s = store.sync_state().map_err(err)?;
    let lock = store.lock_state().map_err(err)?;
    let backend = if lock.active {
        "uwulock"
    } else if s.paired() {
        "uwusync"
    } else {
        "none"
    };
    Ok(SyncStatus {
        paired: s.paired(),
        server_url: s.server_url,
        tls_fingerprint: s.tls_fingerprint,
        device_id: s.device_id,
        paired_ms: s.paired_ms,
        last_sync_ms: s.last_sync_ms,
        last: sync.last.lock().clone(),
        pending: store.pending_count().unwrap_or(0),
        running: sync.running.load(Ordering::SeqCst),
        vault: store.vault_status().map_err(err)?,
        withheld: store.withheld().unwrap_or_default(),
        backend,
        lock: crate::lock::LockStatus::of(lock, &sync),
    })
}

/// Whether the vault should be remembered on this device after pairing: only
/// if it was before. A remembered vault opens for anything running as this
/// user, so that is a choice the person makes where they can see it — the
/// vault dialog's checkbox, the next time it asks — never one pairing makes
/// for them.
pub(crate) fn wants_remembered(store: &Store) -> bool {
    store.vault_is_remembered().unwrap_or(false)
}

/// Keep a remembered vault remembered: a vault key that changed (joining
/// another account's vault) needs sealing again.
pub(crate) fn keep_remembered(store: &Store, was_remembered: bool) {
    if was_remembered {
        if let Err(error) = store.remember_vault(crate::device::protect) {
            tracing::warn!(%error, "could not remember the vault again");
        }
    }
}

/// A pass now, instead of at the next tick.
#[tauri::command]
pub(crate) fn sync_now(sync: State<'_, Sync>) {
    sync.poke();
}

/// Stop syncing on this device. The hosts stay; the vault is wrapped again
/// without the account key, so the master password alone opens it once more.
/// The server is told this device is gone, as far as it can be reached.
#[tauri::command]
pub(crate) async fn sync_disconnect(app: AppHandle, password: String) -> SyncResult<()> {
    let password = Zeroizing::new(password);
    blocking(&app, move |app, store, sync| {
        let state = store.sync_state()?;
        if !state.paired() {
            return Ok(());
        }
        // The password first, against the vault as it is: wrong means nothing
        // changes.
        let header = store
            .vault_header()?
            .ok_or_else(|| SyncFailure::error("there is no vault"))?;
        let account_key = flow::account_key(store, crate::device::unprotect_sync)?;
        let unlocked = header
            .unlock_with(password.as_bytes(), account_key.as_ref())
            .map_err(|_| SyncFailure::PasswordWrong)?;
        drop(unlocked);
        if store.vault_status()? != VaultStatus::Unlocked {
            store.unlock_vault_with(password.as_bytes(), account_key.as_ref())?;
        }
        if let (Some(me), Ok(server)) = (state.device_id, server(store, sync)) {
            if let Err(error) = server.revoke(me, None) {
                tracing::info!(%error, "the server could not be told this device left");
            }
        }
        store.rewrap_vault(password.as_bytes(), None)?;
        store.forget_enrolment()?;
        *sync.server.lock() = None;
        *sync.last.lock() = None;
        let _ = app.emit("sync:status", ());
        Ok(())
    })
    .await
}

/// The account key this device kept, for unlocking a vault that needs one.
/// `None` when it isn't paired, or what it kept no longer opens.
pub(crate) fn kept_account_key(store: &Store) -> Option<uwurdp_vault::AccountKey> {
    flow::account_key(store, crate::device::unprotect_sync)
        .ok()
        .flatten()
}
