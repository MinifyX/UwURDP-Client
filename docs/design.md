# Design

UwURDP looks like every UwU app because it is built from the suite's design
package, [@uwusuite/design](https://github.com/MinifyX/UwUSuite-Design): its
tokens, UwU Sans and the font picker, light, dark and high contrast, the
motion rules, the icons (Lucide through `Icon` and `ICONS`), the components
(Button, IconButton, Dialog, Switch, Segmented, SettingRow, StatusDot,
TitleBar, Wordmark, Menu, PasswordInput, …), drag and drop
(`startPointerDrag`) and the painted Nyu. The rules for all of that live there, in its
`docs/` (color, typography, icons, components, window, motion, nyu, tone), and
the way an app moves onto it in its
[docs/migration.md](https://github.com/MinifyX/UwUSuite-Design/blob/main/docs/migration.md).

This page is only about what is special about UwURDP. The remote desktop is
the one place that belongs to someone else: UwURDP frames it and otherwise
keeps out of its way.

## Where things are

- `apps/desktop/src/styles/index.css` imports Tailwind, the package's
  `tailwind.css` and `font-picker.css`, then the app's own sheets into
  Tailwind's `components` layer (a utility class always wins over them):
  `app.css` (shell, certificates, import, settings, update hint),
  `sidebar.css` (host tree, workspaces, groups, dragging), `workspace.css`
  (tab bar, toolbar, notices, overlays), `forms.css` (the host form and the
  dialogs' fields), `features.css` (sync, drives, startup hosts) and
  `rdp.css` (the desktop, full screen, the overview).
- Theme, contrast and motion: Settings → Darstellung, through the package's
  `useAppearance()` (`lib/appearance.ts`); `/boot.js` (the package's
  `bootScript()`, emitted by `vite.config.ts`) puts them on `<html>` before
  the first paint. UwURDP is dark until the person picks something.
- The font: Settings → Darstellung → Schrift, the package's choices and
  `applyUiFont()`, per device. A stored font that is no longer offered falls
  back to UwU Sans.
- What a build can do (GitHub download or Mac App Store): `lib/build.ts`
  hides updates, H.264, "Alle Laufwerke" and the RDCMan scan where the build
  has none (docs/app-store.md).

## What is UwURDP's own

- **The desktop is always dark and pixel-exact.** Whatever the app's theme,
  the area a remote desktop sits in uses the package's `stage-*` tokens: the
  letterbox around a scaled desktop, the dimmed last picture of a
  disconnected session, full screen and its connection bar, the overview
  tiles. The canvas itself is never tinted, filtered, rounded or scaled by
  CSS at 1:1 (`image-rendering: pixelated`); only "Einpassen" scales it,
  smoothly.
- **Tabs** (`TabBar.tsx`) sit above the desktop, one per session: pink top
  edge on the active one, a status dot (connecting pulses pink, online mint,
  disconnected grey), a small number on a second tab to the same host. The
  overview is a tab of its own.
- **Host tree** (`HostList.tsx`): two workspaces, Privat and Business
  (renamable), groups that fold, hosts and groups moved by dragging, a
  context menu (the package's `Menu` opened at the pointer, `at={{ x, y }}`);
  dragging through the package's `startPointerDrag`, so it also works on
  Windows, where Tauri's file drop swallows HTML5 drag events.
- **Disconnect is a state, not a modal.** The tab keeps the last picture,
  dimmed, with the reason and a reconnect button over it.
- **Dialogs** are the package's `Dialog` (`components/Modal.tsx`): a click
  beside a dialog doesn't close it, focus starts on the safe choice
  (`data-autofocus`, never on a `data-secondary` button). Native checkboxes
  in the suite's colours where a list is picked from, `Toggle`/`Switch` for
  on/off settings, native selects in the control look.
- **Keyboard**: inside the desktop every key belongs to the server, except
  mstsc's Ctrl+Alt combinations (Ctrl on a Mac too). On a Mac ⌘ is the
  Windows key there and ⌘ with a key reaches the server as Windows+key, like
  in Microsoft's Windows App; only the app's own commands stay on the Mac
  (`lib/mac-keys.ts`): ⌘Q, ⌘W, ⌘,, ⇧⌘1 … 9 and the full screen (⇧⌘↩, ⌃⌘F).
  A Ctrl tap goes to the server before them, so the Start menu stays shut.
- **Windows and Linux**: the package's `TitleBar` with the Wordmark and the
  settings button; a double-click maximizes once (`useTauriWindow`).
- **macOS** (package `docs/macos.md`): the system's title bar with the
  traffic lights (`tauri.macos.conf.json`), the title bar's actions in the
  menu bar (`setMacMenu()` in `App.tsx`): Einstellungen … on ⌘,, Ablage with
  Host hinzufügen (⌘N), Import, Export and **Tab schließen** (⌘W while a tab
  is open), Darstellung → Übersicht (⌘⇧O), a **Verbindung** menu (Strg+Alt+Entf,
  Einpassen, Vollbild, weiterer Tab ⌘⇧D, Trennen/Neu verbinden). With no tab
  open ⌘W hides the window and a click on the Dock icon brings it back. ⌘Q,
  the Dock and logging out go through the `uwu-macos` quit guard, which still
  asks while sessions are open. Tooltips write shortcuts the platform's way
  (`lib/shortcuts.ts`, `withShortcut()`).
- **App icons** are the sticker icons (v2) from UwUSuite-Design
  (`brand/app-icons-v2/icons/uwurdp-*.svg`), copied into `brand/` and turned
  into the platform files with the package's tool:
  `pnpm --filter @uwurdp/desktop icons` (`uwu-icons`), which also sets the
  Dock icon into Apple's grid. The title bar's wordmark shows the taskbar
  sticker.

## Nyu

The package's painted Nyu (package `docs/nyu.md`), UwURDP's prop pose is
`monitor`. The poses live in the public MinifyX/Nyu repo (all rights reserved,
never committed here): `main.tsx` (and the installer's) calls
`loadNyuPoses('/nyu/')`, and the CI builds copy them into `apps/*/public/nyu/`
with the package's `nyu-assets` action (no token, `require: true`, so CI fails
instead of building without Nyu). A local `pnpm release --build-windows` has no
Nyu (it warns).

| Scene        | When                                           |
| ------------ | ---------------------------------------------- |
| `pick`       | No tab open — pick a host                      |
| `connecting` | A tab waiting for its connection (floats)      |
| `sleepy`     | The overview with nothing open                 |
| `done`       | Import, export or the move to UwULock finished |
| `vault`      | Creating or unlocking the vault                |
| `welcome`    | Settings → Sync before a server is connected   |
| `keys`       | The recovery kit                               |
| `goodbye`    | Closing with sessions still open               |
| `about`      | Settings → Über UwURDP                         |

A connection that failed shows no Nyu: real errors are text only.

## Tone of voice

The suite's tone (package `docs/tone.md`), with one rule that is not
negotiable here: **security is never playful.** A changed certificate, a
failed vault unlock, a rejected login: no kaomoji, no Nyu. RDP certificates
renew on their own every few months, so the certificate dialog will be seen
for harmless reasons — that is exactly why it stays plain: two buttons, focus
on the safe one, the thumbprint Windows shows so it can be compared with the
server itself.
