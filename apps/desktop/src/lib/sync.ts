/**
 * Settings → Sync, the page's side: signing in to UwULock, and for a device
 * still on UwUSync (discontinued) the move from there.
 *
 * Every secret the page types — the master password, the codes — goes
 * straight into one command and is not kept.
 */

import { invoke } from '@tauri-apps/api/core';
import type { VaultStatus } from './session';

export type SyncReport = {
  pulled: number;
  pushed: number;
  conflicts: number;
  rounds: number;
  apply: { applied: number; rejected: number; hostKeyConflicts: number };
  withheld: Withheld;
};

/**
 * What the other devices' manifests say this one should have and does not:
 * the server is keeping records back or handing out old versions. While
 * `hostKeys` is set, host keys from other devices are not trusted.
 */
export type Withheld = { records: number; hostKeys: boolean };

export type SyncStatus = {
  paired: boolean;
  serverUrl: string | null;
  tlsFingerprint: string | null;
  deviceId: string | null;
  pairedMs: number | null;
  lastSyncMs: number | null;
  last: { atMs: number; report: SyncReport | null; error: string | null } | null;
  pending: number;
  running: boolean;
  vault: VaultStatus;
  withheld: Withheld;
  backend: Backend;
  lock: LockStatus;
};

/** Where this device syncs, if anywhere. */
export type Backend = 'none' | 'uwusync' | 'uwulock';

export type LockStatus = {
  serverUrl: string | null;
  email: string | null;
  /** The session ended: the master password is needed to go on syncing. */
  needsSignIn: boolean;
  /** UwULock's realtime channel is open. */
  live: boolean;
  liveRefused: boolean;
  signedInMs: number | null;
  /** A move from UwUSync began and did not finish. */
  moveStartedMs: number | null;
  /** Moved, and this device may still be removed from UwUSync. */
  leftBehind: boolean;
  /** The server has app sync switched off: syncing waits, the session stays. */
  switchedOff: boolean;
};

/** One way of two-step login the UwULock account has set up. */
export type TwoFactorMethod = {
  provider: number;
  kind: 'authenticator' | 'email' | 'yubikey' | 'duo' | 'u2f' | 'webauthn' | 'other';
  supported: boolean;
  /** For email codes: the masked address the code goes to. */
  hint: string | null;
};

export type TwoFactorInput = { provider: number; code: string; remember: boolean };

export type MoveReport = {
  read: number;
  copied: number;
  alreadyThere: number;
  newerThere: number;
  unreadable: number;
};

export type Difference = { id: string; kind: string; problem: 'missing' | 'older' };

export type LockOutcome =
  | { kind: 'signed-in'; madeSpace: boolean }
  | { kind: 'moved'; report: MoveReport; lastDevice: boolean }
  | { kind: 'two-factor'; methods: TwoFactorMethod[]; message: string | null }
  /** Not the space this device used on the account; `now` null: there is none. */
  | { kind: 'space-changed'; was: string; now: string | null };

/** Take the account's space after all: its id, or null to make a new one. */
export type AcceptSpace = { id: string | null };

export type SyncFailure =
  | { kind: 'vault-locked' }
  | { kind: 'password-wrong' }
  | { kind: 'unreachable'; message: string }
  | { kind: 'refused'; message: string }
  | { kind: 'sign-in' }
  | { kind: 'switched-off' }
  | { kind: 'login-refused'; message: string }
  | { kind: 'keys-lost' }
  | { kind: 'no-key-pair' }
  | { kind: 'weaker-kdf'; message: string }
  | { kind: 'space-left' }
  | { kind: 'move-check'; differences: Difference[] }
  | { kind: 'error'; message: string };

export function asSyncFailure(error: unknown): SyncFailure {
  if (typeof error === 'object' && error !== null && 'kind' in error) {
    return error as SyncFailure;
  }
  return { kind: 'error', message: String(error) };
}

export const syncStatus = () => invoke<SyncStatus>('sync_status');

export const syncNow = () => invoke<void>('sync_now');
export const syncDisconnect = (password: string) => invoke<void>('sync_disconnect', { password });

/**
 * Sign in to UwULock and sync through it. `twoFactor` once the server asked
 * for a code, `acceptSpace` once the person agreed to another space.
 */
export const lockSignIn = (
  serverUrl: string,
  email: string,
  password: string,
  twoFactor: TwoFactorInput | null,
  acceptSpace: AcceptSpace | null,
) => invoke<LockOutcome>('lock_sign_in', { serverUrl, email, password, twoFactor, acceptSpace });

/**
 * Whether the UwULock Server at this address has app sync switched off. False
 * for a server that says nothing about it or can't be reached.
 */
export const lockAppSyncOff = (serverUrl: string) =>
  invoke<boolean>('lock_app_sync_off', { serverUrl });

export const lockSendEmailCode = (serverUrl: string, email: string, password: string) =>
  invoke<void>('lock_send_email_code', { serverUrl, email, password });

/** The one-click move from UwUSync to UwULock. */
export const lockMove = (
  serverUrl: string,
  email: string,
  password: string,
  twoFactor: TwoFactorInput | null,
  acceptSpace: AcceptSpace | null,
) => invoke<LockOutcome>('lock_move', { serverUrl, email, password, twoFactor, acceptSpace });

/** After the move: remove this device from UwUSync, or leave it listed there. */
export const lockLeaveUwusync = (revoke: boolean) => invoke<void>('lock_leave_uwusync', { revoke });
export const lockForgetMove = () => invoke<void>('lock_forget_move');
export const lockSignOut = (password: string) => invoke<void>('lock_sign_out', { password });

