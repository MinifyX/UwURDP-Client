# Security review, December 2026

Dated 2026-12-03, against `git diff v0.2.0-beta.6..097abed -- . ':!Cargo.lock'`
on branch `fix/clipboard-files` (0.2.0-beta.7). Release notes and version
numbers left out.

The round is the clipboard:

- **Request queue** (`clipboard/mod.rs`): the backend keeps every format
  data request it sent in `sent`, oldest first, instead of one `in_flight`
  slot that timed out after 15 s; a slow answer stops blocking the next
  request but still pairs with its own. At most `MAX_UNANSWERED` (8).
- **Windows**: `set_files` empties the clipboard before it puts `CF_HDROP`
  there (`local.rs`).
- **GTK3 file managers** (`local.rs`): when there is no `text/uri-list`, text
  of the form `x-special/nautilus-clipboard` / `copy` / `file://…` lines is
  read as a file list (`nautilus_files`, `percent_decode`).
- **arboard `wayland-data-control`**: on Wayland the clipboard is read through
  the data-control protocol (`wl-clipboard-rs` 0.9.5) instead of XWayland.
- **Full screen CSS** (`rdp.css`), layout only.

## The trust boundary

As before: the RDP server may be hostile. It decides what its clipboard holds
and what it asks for, and must not get anything from this computer the user
did not copy while the session is open. The local clipboard is written by
every local app, a web page in the browser included (on a copy).

## Findings

One High finding, fixed before the release. The rest stand.

| Severity | Where                                | What                                                                   |
| -------- | ------------------------------------ | ---------------------------------------------------------------------- |
| High     | `local.rs` `files`, `mod.rs` `store` | Text the server copied was read back as a file list and offered to it  |
| Low      | `local.rs` `nautilus_files`          | Any local text with the Nautilus header is taken as copied files       |
| Low      | `mod.rs` `pump`                      | Eight requests the server never answers stop server-to-local copy      |
| Info     | `mod.rs` `answered`                  | An unsolicited response can take the slot of a request not yet encoded |
| Info     | `local.rs` `nautilus_files`          | `file://host/path` and relative paths are not rejected                 |
| Info     | arboard `wayland-data-control`       | Reads are unbounded and block while holding `ONE_AT_A_TIME`            |
| Info     | arboard `wayland-data-control`       | On Wayland, local copies now reach the server without window focus     |

### CB-H1, High — server text came back as a file offer

**Ort.** `crates/uwurdp-core/src/clipboard/local.rs` `Arboard::files` (the new
`Err(_) => nautilus_files(get_text)` arm), together with `Worker::store` /
`absorb` and `WorkerMsg::Initial` → `announce_current` in `mod.rs`.

**Ursache.** Text the server copies is written to the local clipboard as
plain text (`store`). `files()` falls back to parsing plain text as a
Nautilus file list whenever there is no `text/uri-list`, on every platform.
So a server could copy text in that form naming any local path. `absorb`
keeps the same session from announcing it at once, but a new Monitor Ready
from the server (`announce_current` resets what was seen) or any other open
session's worker (they share the one clipboard) then reads it as files and
sends `SendInitiateFileCopy`; the server can fetch their contents through
`FileContentsRequest` with no prompt. The user never copied those files.
Before this branch the server could only produce text, HTML or a picture
locally, never a file list.

**Fix (done).** `ONE_AT_A_TIME` now holds the hash of the last text any
session wrote (`set_text`); `files_in_text` refuses to read that text as
files. The Nautilus fallback runs only on Linux/BSD
(`cfg!(all(unix, not(target_os = "macos")))`), where those file managers
exist. Test: `local::tests::text_from_the_server_is_never_read_as_files`.

### CB-L1, Low — any local text with the Nautilus header counts as files

**Ort.** `local.rs` `nautilus_files`.

**Ursache.** arboard cannot ask whether `x-special/gnome-copied-files` is
on offer, so the header line is the only sign. A local app, or a web page
that rewrites a copy (`copy` event), can put such text there; if the user
then has a session open, the named files are offered to the server instead
of the text. Needs a local foothold and a guessed path; the server still has
to fetch them, and a user pasting sees files instead of text.

**Fix.** Check for the `x-special/gnome-copied-files` target before trusting
the text (needs a target list from X11/Wayland, which arboard does not
expose), or offer Nautilus-text files only after the user confirms. Left
for now.

### CB-L2, Low — eight unanswered requests stop server-to-local copy

**Ort.** `mod.rs` `ClipboardBackend::pump`, `MAX_UNANSWERED`.

**Ursache.** Entries in `sent` leave only when the server answers; old
generations never expire. A server that ignores eight requests leaves the
queue full for the rest of the session. No growth (queue ≤ 2 per copy,
`sent` ≤ 8, channel cap 64 never reached) and no panic; the server only
stops its own clipboard reaching the user.

**Fix.** None needed for safety. If it shows up with real servers, drop
entries older than a few minutes once `sent` is full — but only together
with the channel, which pairs by order too.

### CB-I1, Info — an unsolicited response can take a fresh request's slot

**Ort.** `mod.rs` `pump` / `answered` / `refused`.

**Ursache.** `pump` pushes to `sent` before the session loop encodes the
request. A `FormatDataResponse` the server sends unasked in between pops
that entry (the channel forwards it, its own list being empty); the real
answer later finds `sent` empty and is dropped, and `refused` could then pop
the wrong end. Effect: one fetch lost or the server's own data stored; the
server controls that data anyway. No panic.

**Fix.** None needed.

### CB-I2, Info — host and relative forms in `file://` lines

**Ort.** `local.rs` `nautilus_files`.

**Ursache.** `file://host/x` becomes the relative path `host/x`, resolved
against the process's working directory. Only paths that exist are kept,
and absolute ones were possible anyway. Malformed escapes (`%` at the end,
non-hex) drop the whole list; `%00` gives a path `exists()` rejects. No
panic, no unbounded work beyond the text's own size.

**Fix.** Optional: keep only `is_absolute()` paths.

### CB-I3, Info — data-control reads

**Ort.** arboard 3.6.1 `platform/linux/wayland.rs` `handle_clipboard_read`.

**Ursache.** `read_to_end` on the pipe from the offering app, with no size
or time limit, under `ONE_AT_A_TIME`. A local app that offers endless data
or never closes the pipe stalls or bloats every session's worker. Local
only; the server cannot cause it. `wl-clipboard-rs` reads in-process (no
child process, no fork on the read path); arboard sets `foreground` only
for `WaitConfig::Forever`, which is not used.

**Fix.** Upstream; or read through `wl-clipboard-rs` directly with a cap.

### CB-I4, Info — Wayland reads without focus

With data-control the worker sees every local copy, also while the window is
in the background, and announces it to each open server, which may then read
the text (delayed rendering). That is what X11, Windows and macOS already
did and what mstsc does; on Wayland via XWayland changes were only seen with
focus. Password managers' copies reach the server like any other while a
session is open. Worth one line in the docs; no change.

## Checked and fine

- **Pairing.** `ironrdp-cliprdr` 0.9 pops its `pending_format_data_requests`
  for every response, never clears it, and keeps it across a new
  FormatList; `sent` does the same, so both stay aligned. Responses with
  nothing pending go to the backend and `answered` returns `None`. The
  channel's own cap (64, which fails a paste by calling
  `on_format_data_response`, i.e. pops the front) is never reached with 8.
- **Generations.** Answers to an older copy are popped and dropped;
  `deliver_if_complete` waits only for the current generation, so a late
  answer cannot complete or overwrite a newer copy.
- **Sizes.** Response bodies are bounded by the channel's PDU reassembly and
  decoded by the unchanged `formats` functions (reviewed in November); file
  lists go through IronRDP's `sanitize_file_path` and `files::plan` as before.
- **Windows `clear` before `set_files`.** A failed `clear` returns the error
  and sets nothing; the gap between the two calls only lets another app win
  the clipboard, as with any write.
- **New dependencies.** `wl-clipboard-rs` 0.9.5 with `wayland-client`,
  `wayland-protocols(-wlr)`, `os_pipe`, `tree_magic_mini` (via arboard's feature;
  MIME sniffing is unused, arboard always names the type);
  no network, no build script beyond protocol code, used only for local
  clipboard reads and writes.
- **CSS.** Grid columns only.
