import { Button, Icon, ICONS } from '@uwusuite/design';
import { listen } from '@tauri-apps/api/event';
import { useCallback, useEffect, useState } from 'react';
import { t, useLanguage } from '../lib/i18n';
import {
  syncDisconnect,
  syncNow,
  syncStatus,
  lockForgetMove,
  type LockOutcome,
  type SyncStatus,
} from '../lib/sync';
import { LockOverview, LockSignInForm, MoveDone } from './LockSync';
import { NyuScene } from './nyu/scenes';
import {
  ago,
  APP_SYNC_OFF,
  PassDetails,
  PasswordConfirm,
  syncDot,
  useAppSyncOff,
} from './SyncParts';
import { VaultDialog } from './VaultDialog';

/**
 * Settings → Sync. Syncing nowhere yet: sign in to UwULock. Still on UwUSync,
 * which is discontinued: a calm notice and the move to UwULock (or leaving).
 * On UwULock: see `LockSync`.
 */
export function SyncSettings() {
  useLanguage();
  const [status, setStatus] = useState<SyncStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [signingIn, setSigningIn] = useState(false);
  const [moved, setMoved] = useState<Extract<LockOutcome, { kind: 'moved' }> | null>(null);

  const refresh = useCallback(() => {
    void syncStatus()
      .then(setStatus)
      .catch((e) => setError(String(e)));
  }, []);

  useEffect(() => {
    refresh();
    const stop = listen('sync:status', refresh);
    // "vor 2 Minuten" moves on by itself.
    const timer = window.setInterval(refresh, 20_000);
    return () => {
      window.clearInterval(timer);
      void stop.then((unlisten) => unlisten());
    };
  }, [refresh]);

  if (!status) {
    return <p className="setting-description">{error ?? t('Wird geladen…')}</p>;
  }

  if (moved) {
    return (
      <MoveDone
        outcome={moved}
        leftBehind={status.lock.leftBehind}
        onDone={() => {
          setMoved(null);
          refresh();
        }}
      />
    );
  }

  if (status.backend === 'uwulock') {
    return <LockOverview status={status} onChanged={refresh} />;
  }

  if (!status.paired) {
    if (signingIn) {
      return (
        <LockSignInForm
          mode="sign-in"
          status={status}
          onBack={() => setSigningIn(false)}
          onDone={() => {
            setSigningIn(false);
            refresh();
          }}
        />
      );
    }
    return (
      <div className="sync-intro">
        <NyuScene name="welcome" className="sync-scene" />
        <p className="dialog-lead">
          {t(
            'Mit deinem UwULock-Konto bleiben Hosts, Gruppen und Passwörter auf allen deinen Geräten gleich – im selben Konto wie deine Passwörter, Ende-zu-Ende-verschlüsselt. Der Server sieht davon nur verschlüsselte Blöcke.',
          )}
        </p>
        <div className="sync-choices">
          <button className="sync-choice" onClick={() => setSigningIn(true)}>
            <Icon icon={ICONS.vault} size="lg" />
            <span>
              <b>{t('Mit UwULock anmelden')}</b>
              <small>
                {t(
                  'Jedes Gerät gleich: Server-Adresse, E-Mail und Master-Passwort deines UwULock-Kontos, dazu die Zwei-Faktor-Anmeldung, falls eingerichtet.',
                )}
              </small>
            </span>
          </button>
        </div>
        <p className="setting-description">
          {t('Einen Server aufsetzen: siehe github.com/MinifyX/UwULock-Server.')}
        </p>
      </div>
    );
  }

  return (
    <OnUwUSync
      status={status}
      onChanged={refresh}
      onMoved={(outcome) => {
        if (outcome.kind === 'moved') setMoved(outcome);
        refresh();
      }}
    />
  );
}

// ── Still on UwUSync ──────────────────────────────────────────────────────

/**
 * A device still paired with UwUSync, which is discontinued: it keeps syncing
 * there for now, and the page points calmly to the move. Local data stays
 * either way.
 */
function OnUwUSync({
  status,
  onChanged,
  onMoved,
}: {
  status: SyncStatus;
  onChanged: () => void;
  onMoved: (outcome: LockOutcome) => void;
}) {
  useLanguage();
  const [moving, setMoving] = useState(false);
  const [forgettingMove, setForgettingMove] = useState(false);
  const [leaving, setLeaving] = useState(false);
  const [unlocking, setUnlocking] = useState(false);
  // A move that began knows its server: said here when it has app sync off.
  const moveServerOff = useAppSyncOff(status.lock.moveStartedMs ? status.lock.serverUrl : null);

  const locked = status.vault !== 'unlocked';

  if (moving) {
    return (
      <LockSignInForm
        mode="move"
        status={status}
        onBack={() => setMoving(false)}
        onDone={(outcome) => {
          setMoving(false);
          onMoved(outcome);
        }}
      />
    );
  }

  return (
    <>
      <div className="setting-row">
        <div className="setting-text">
          <p className="setting-label">{t('Zu UwULock umziehen')}</p>
          <p className="setting-description" id="uwusync-move-note">
            {moveServerOff
              ? APP_SYNC_OFF()
              : status.lock.moveStartedMs
                ? t(
                    'Ein Umzug hat {when} begonnen und ist nicht fertig geworden. Bis er fertig ist, synchronisiert dieses Gerät weiter über UwUSync.',
                    { when: ago(status.lock.moveStartedMs) },
                  )
                : t(
                    'UwUSync wird nicht mehr weiterentwickelt. Bis du umziehst, synchronisiert dieses Gerät weiter wie bisher. Mit einem Klick ziehen Hosts und Passwörter zu UwULock um, UwURDP prüft die Kopie vorher. Auf diesem Gerät bleibt alles da.',
                  )}
            {locked && !moveServerOff && <> {t('Zuerst den Tresor entsperren.')}</>}
          </p>
        </div>
        <div className="setting-control">
          {status.lock.moveStartedMs && (
            <Button
              variant="ghost"
              disabled={forgettingMove}
              onClick={() => {
                setForgettingMove(true);
                void lockForgetMove().finally(() => {
                  setForgettingMove(false);
                  onChanged();
                });
              }}
            >
              {t('Verwerfen')}
            </Button>
          )}
          <Button
            variant="primary"
            onClick={() => setMoving(true)}
            disabled={locked || moveServerOff}
            title={moveServerOff ? APP_SYNC_OFF() : undefined}
            aria-describedby="uwusync-move-note"
            icon={ICONS.export}
          >
            {status.lock.moveStartedMs ? t('Fortsetzen…') : t('Umziehen…')}
          </Button>
        </div>
      </div>

      <div className="setting-row">
        <div className="setting-text">
          <p className="setting-label">
            <span className="sync-dot" data-state={syncDot(status)} />
            {t('Verbunden mit {server}', { server: status.serverUrl ?? '' })}
          </p>
          <PassDetails status={status} />
          {status.tlsFingerprint && (
            <p className="setting-description">
              {t('Gepinnt:')} <code className="sync-fingerprint">{status.tlsFingerprint}</code>
            </p>
          )}
        </div>
        <div className="setting-control">
          {locked ? (
            <Button onClick={() => setUnlocking(true)} icon={ICONS.unlocked}>
              {t('Entsperren')}
            </Button>
          ) : (
            <Button
              onClick={() => {
                void syncNow().then(() => window.setTimeout(onChanged, 400));
              }}
              disabled={status.running}
              icon={ICONS.refresh}
            >
              {t('Jetzt synchronisieren')}
            </Button>
          )}
        </div>
      </div>

      <div className="setting-row">
        <div className="setting-text">
          <p className="setting-label">{t('Trennen')}</p>
          <p className="setting-description">
            {t(
              'Dieses Gerät synchronisiert nicht mehr. Hosts und Tresor bleiben hier, das Master-Passwort allein öffnet ihn wieder.',
            )}
          </p>
        </div>
        <div className="setting-control">
          <Button variant="danger" onClick={() => setLeaving(true)}>
            {t('Trennen…')}
          </Button>
        </div>
      </div>

      {leaving && (
        <PasswordConfirm
          title={t('Vom Server trennen?')}
          lead={t(
            'Der Tresor wird wieder nur mit dem Master-Passwort verschlüsselt. Die anderen Geräte synchronisieren weiter.',
          )}
          action={t('Trennen')}
          run={(password) => syncDisconnect(password)}
          onCancel={() => setLeaving(false)}
          onDone={() => {
            setLeaving(false);
            onChanged();
          }}
        />
      )}
      {unlocking && (
        <VaultDialog
          reason={t('Der Sync braucht den offenen Tresor, um zu ver- und entschlüsseln.')}
          onDone={() => {
            setUnlocking(false);
            onChanged();
            void syncNow();
          }}
          onCancel={() => setUnlocking(false)}
        />
      )}
    </>
  );
}
