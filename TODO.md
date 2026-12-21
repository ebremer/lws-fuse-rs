# lws-fuse-rs: plan

An all-Rust [W3C Linked Web Storage](https://w3c.github.io/lws-protocol/lws10-core/) client that
mounts an LWS storage as a local drive. It is the Rust counterpart of the Java client in
`D:\lws\lws-fuse` (called "the Java client" below; class names refer to its
`src/main/java/com/ebremer/lws/fuse/`).

**Done means:** one native binary, no JVM, that does what the Java client does on Windows and
Linux, against the LWS drafts of 2026-12-18 (`w3c/lws-protocol` `e72696c`, the newest commit on
`main` when this was written, 2026-12-19).

**Status:** Phases 0 to 7 and 10 are done: on Windows and Linux a storage can be mounted after signing in, and
files can be read, changed, renamed and moved. `scripts/release.sh` builds the files of a release; none has been
published yet. Left is macOS (Phase 9), which is optional. Servers of older drafts (Phase 8) were dropped on
2026-12-20 (D4).

---

## 1. Decisions

D1 and D2 were confirmed on 2026-12-19, and D4 was changed on 2026-12-20. The others are defaults, which the rest
of the plan assumes.

| # | Decision | Default | Why | Alternative |
|---|---|---|---|---|
| D1 | Protocol code | **Build on the `lws-client` Rust crate** (`D:\lws\lws-client\rust`), as a git dependency pinned to a commit | It already has discovery, listings, CRUD, linksets, token exchange, `did:key`/CID/SAML credentials and JWTs, follows `e72696c`, and is yours and MIT | Port `LWSClient` and `LwsAuthProvider` afresh: self-contained, but a second copy of security-critical code to update with every draft |
| D2 | Where its gaps are fixed | **In `lws-client`**, where the fault is the library's (Phase 1); here otherwise | Other users of the crate benefit | Work around all of them here; possible, but means our own `Authenticator` |
| D3 | Windows binding | **`winfsp_wrs`** (MIT) | Prebuilt bindings, works here (section 2) | `winfsp`: more active, but LGPL-3.0-only, and its build runs bindgen, which needs LLVM (not installed here) |
| D4 | Servers of older drafts | **Dropped** (was Phase 8, "supported, but late") | Every server found that people can run follows the current drafts: `lws-server`, `lwsd` and Halcyon. The only others are an `lws-server` of January 2026 and a plugin for an unreleased Community Solid Server. Sending credentials to servers without an LWS challenge would need its own rules against downgrades | Support them, as the Java client does (see Out of scope for what that takes) |
| D5 | macOS | **Last, and optional** (Phase 9) | `fuser` 0.21 needs macOS 27 and macFUSE 5.5 or later, and there is no Mac here to test on | Leave it out |

D1 has one cost: crates.io refuses crates with git dependencies, so publishing there needs
`lws-client` published first. GitHub release binaries are not affected.

## 2. What was checked (2026-12-19)

- **`lws-client` Rust crate:** its whole suite passes here, 80 tests, including the interop scenario
  against its Node mock server. The repository can be cloned anonymously, and its pushed `HEAD` is
  `c84506d10a8e6acc9529aa088d3dc5e9fc713f10`, the commit to pin first.
- **`winfsp_wrs` 0.4.1:** a throwaway filesystem built without LLVM, mounted at a directory, listed,
  read back a 3 MiB file intact, and unmounted cleanly. It also showed:
  - WinFsp fails *every* open with "Incorrect function" unless Create, Open **and** Overwrite are all
    defined, even for a read-only mount.
  - Reading the file in 4 KiB pieces reached the filesystem as 769 separate reads, so read-ahead is
    essential. Reading it whole included one 3 MiB read, so reads can also be very large.
  - `Close` can arrive long after the program closed the file (3 cleanups, but only 2 closes, by
    unmount). Uploads must happen in `Cleanup`.
- **`fuser` 0.21** (P0-5): the same throwaway filesystem mounted as an ordinary user in WSL Ubuntu 24.04,
  without libfuse, listed, read back intact, and unmounted cleanly. It also showed:
  - Requests can be answered from tokio tasks, so one session thread doesn't make reads wait in line.
  - An error from `flush` reaches the program's `close()`, unlike on Windows.
  - The kernel does its own read-ahead, but only 128 KiB at a time: 24 reads for the 3 MiB file, however
    it is read. Our larger windows still save requests.

## 3. Design

```
 programs ── kernel ─┬─ WinFsp ── adapter/winfsp.rs (winfsp_wrs, path-based)  ─┐
                     └─ FUSE ──── adapter/fuse.rs   (fuser, inode-based)      ─┤
                                                                               ▼
 lws-fuse-core   vfs/      handles, spooled buffers, read-ahead, caches, rename, recovery
                 storage/  path ↔ URI, listings, retries, conditional writes, moves
                 auth/     credentials, browser login, token and key files
                                                                               ▼
 lws-client      HTTP, protocol model, token exchange (tokio + reqwest)
```

```
Cargo.toml               workspace: edition 2024, MSRV 1.87, shared lints
crates/lws-fuse-core/    library, #![forbid(unsafe_code)], no FUSE dependency
crates/lws-fuse/         binary: command line, the two adapters, signals
crates/private-files/    files that only the user can read; the Windows part needs `unsafe`
crates/lws-mock/         test-only mock LWS server and OpenID provider
docs/                    for users
scripts/                 to build a release
```

Rules that follow from this:
- **All behavior lives in `core`.** Adapters only translate types and error codes. So the filesystem
  tests run on any machine, with no FUSE driver (the Java client's 35 need one, or are skipped).
- **Core is async; the kernel callbacks are not.** One multi-thread tokio runtime; callbacks use
  `Handle::block_on`. No lock is held across network I/O, as in `OpenFile`.
- **No panic may cross into C.** Each callback is wrapped in `catch_unwind` and reports an I/O error.
- **Failures are typed.** One error enum with the kinds of `LWSException`, and one table each to errno
  and NTSTATUS.

| Crate | Version now | For | Licence |
|---|---|---|---|
| `lws-client` | git, pinned | protocol, token exchange, ES256, `did:key` | MIT |
| `tokio`, `reqwest` | 1.54, 0.13 | runtime; HTTP (through `lws-client`; here only to stream a file) | MIT; MIT or Apache-2.0 |
| `fuser` | 0.21 | Linux (and macOS) mounts | MIT |
| `winfsp_wrs` | 0.4 | Windows mounts | MIT |
| `clap`, `tracing`, `tracing-subscriber` | 4.6, 0.1, 0.3 | command line, logging | MIT (clap also Apache-2.0) |
| `tempfile`, `windows-sys`, `libc` | 3.27, 0.101, 0.2 | spool files; owner-only ACLs; flags and users | MIT or Apache-2.0 |
| `oxttl`, `oxrdf` | 0.2, 0.3 | descriptions and access rules; set the MSRV | MIT or Apache-2.0 |
| `serde_json`, `percent-encoding`, `httpdate`, `bytes` | 1.0, 2.3, 1.0, 1.12 | listings, names, `Retry-After`, bodies | MIT (all but `bytes` also Apache-2.0) |
| `lru`, `fs4` | 0.19, 1.1 | the path cache; free disk space | MIT (`fs4` also Apache-2.0) |
| `hyper`, `hyper-util`, `http-body-util` (tests only) | 1.13, 0.1, 0.1 | mock servers; `axum` would add headers that the tests must be able to leave out | MIT |

## 4. Gaps in `lws-client` for a filesystem

Found by comparing its source with the Java client's.

| # | Gap | Effect on a mount | Fix |
|---|---|---|---|
| G1 | Its timeout (30 s by default) covers the whole request, body included. Passing your own `reqwest` client avoids that, but turns off its per-hop redirects | Large transfers are cut off | Done here (P2-3): its limit is out of the way, ours is on silence |
| G2 | A streamed body can't be replayed: after a `401` it is not retried, and the refused token stays cached | Large saves fail when a token is revoked | Done here (P4-2, P7-9): the token is replaced as the refusal says, then the upload is sent again |
| G3 | A refused token is always exchanged again, however new, even for `insufficient_scope` | Browsing files you may not read hammers the authorization server | Done here (P7-7). For other users P1-3 |
| G4 | Only the first `resource_metadata` challenge of a `401` is tried | Fails where a later one would work | Done here (P7-2). For other users P1-3 |
| G5 | A URL outside its realm URI (say, a URN realm) gets its token for one retry only | A refused request and a token exchange for *every* request | Done here (P7-2). For other users P1-4 |
| G6 | The move patch doesn't `test` the context's `anchor`, and gives up if the first matching context has no `up` | Moves needlessly become copies | Done here (P6-1): the patch is made here. For other users P1-5 |
| G7 | No retry on `429`, `503` or a dropped connection | Passing faults become I/O errors | Done (P2-3) |
| G8 | One member without a usable `id` fails the whole listing | One bad entry hides a directory | Done (P2-4) |
| G9 | Pages are followed to any origin, and a fixed bearer token without a realm goes to any URL | Token leak | Done (P2-4, P7-1) |
| G10 | A `201` without `Location` is an error, though the resource exists | A save reported as failed | Done (P4-3) |
| G11 | Self-issued JWTs are reused for up to 4 minutes, with the same `jti` | Servers that reject replays refuse the next exchange | Done here (P7-2) |
| G12 | A token for a realm whose name is no `http(s)` URL, such as a URN, is always taken for one to something else | Such a storage cannot be signed in to | Done (P1-7), as it was only possible there |

---

## 5. Phases

Phases 0 to 7 are the first release. Each ends with something that works, and its **Done when** line is
the test to pass before going on. Every ported fix keeps its Java test: the names in those test classes
say what must hold.

### Phase 0: foundations

- [x] **P0-1** Workspace and crates as in section 3; `rustfmt`, `clippy -D warnings`, `cargo-deny` for
  licences and advisories (`deny.toml`), and the `Cargo.lock`.
- [x] **P0-2** Checks on Windows and Linux: format, clippy, tests, the oldest Rust we support, licences and
  advisories. *`scripts/check.sh` does them all on this computer, for Linux in WSL, and is to be run before each
  push. At first they were a GitHub workflow, which never ran.*
- [x] **P0-3** Delay-load `winfsp-x64.dll` (`build.rs`: `/DELAYLOAD` and `delayimp`, as in the spike),
  so that a machine without WinFsp gets a clear message rather than a loader error. *Checked in the
  program's import tables, with and without `build.rs`; not tried on a machine without WinFsp.*
- [x] **P0-4** Error enum with the errno and NTSTATUS tables (port `LWSException` and
  `LWSFileSystem.errno`); logging to stderr with `tracing`.
- [x] **P0-5** Linux spike: the same throwaway filesystem on `fuser`, in WSL. *Results in section 2.*

**Done when** the checks pass on both systems and the Linux spike mounts.

### Phase 1: changes in `lws-client`

*A separate repository, shared by ten clients and one API contract (`design/client-api.md`). Agree on the
changes first, and decide which the other languages should also get. Postponed on 2026-12-19: Phase 2
came first.*

- [x] **P1-1** G1: separate connect and idle-read timeouts, with no limit on the total. *Not needed any
  more: solved here in P2-3.*
- [x] **P1-2** G2: a replayable file body, reopened for each attempt. *Not needed any more: solved here in
  P4-2.*
- [x] **P1-3** G3 and G4: don't replace a token under 10 s old; stop at `insufficient_scope`; try each
  challenge in order. *There the first token that is refused is replaced at once, however new, as the contract of
  `lws-client` wants it: it can have been revoked. Its replacement is not, for 10 s.*
- [x] **P1-4** G5: remember which token a URL's `401` led to (bounded; Java keeps 4096). *There each URL costs a
  token request of its own first, with which the authorization server confirms its realm (Realm Binding in the
  security considerations of the LWS OAuth Profile). `Access` here saves that for further URLs of an origin
  that has got a token for the realm already.*
- [x] **P1-5** G6: `test` the `anchor`, and skip contexts without an `up` link. *There only if the linkset has no
  `ETag`, which makes the test unnecessary. Not needed here any more: solved in P6-1.*
- [x] **P1-7** G12: compare the realm with the token's `aud` as text, too. *Done for Rust (`65fa09f` in
  `lws-client`). Its Go, C#, Java, JavaScript and Python clients have the same fault.*
- [x] **P1-6** Update the pinned commit here. *To `39782b1`, with all of this.*

**Done when** each has a test there that fails without it. Phase 2 does not have to wait for this.

*Only the Rust client of `lws-client` has P1-3 to P1-5. Its contract, `design/client-api.md`, says that the others
may do the same. The tests there guard this: of 22 deliberate breakages, 21 were caught, and the other led to
simpler code.*

### Phase 2: storage layer, reading

- [x] **P2-1** `lws-mock`: port `MockLwsServer` with its switches (paging, ignored `Range`, flat URIs,
  failures) and its request log, which the tests assert on. Also runnable by hand (`cargo run -p
  lws-mock`). *Only what reading needs: `POST`, `PUT` and `DELETE` came with Phase 4, linksets come with
  Phase 6, and `401` challenges with Phase 7, each with the tests that use it.*
- [x] **P2-2** Paths and names. Percent-encode each segment, refuse `.`, `..` and empty ones, and never
  resolve a path as a relative reference (Java's P0-3: a folder named `x:` escaped the mount). Test
  names holding `%2e%2e` and `\`, which the `url` crate treats as `..` and `/`.
- [x] **P2-3** Requests with retries: 3 attempts, 0.5 s then 1 s, or `Retry-After` up to 10 s. Timeouts
  are not retried: 60 s for the answer to begin, and for each further piece of it. *A `POST` is
  only repeated on `429`/`503`, or if no connection was made.*
- [x] **P2-4** Listings: our own tolerant JSON reader (port the JSON half of `ContainerListing`),
  `rel="next"` pages on the storage's origin only, members of other origins dropped.
- [x] **P2-5** Navigation through listings, not URI structure: path cache (100,000, LRU), listings kept
  2 s, one fetch at a time per directory, and a probe of the hierarchical URI if a listing is forbidden.
  *Unlike in the Java client, those waiting for a fetch share its failure too, instead of each trying a
  dead server in turn.*
- [x] **P2-6** `stat` from the parent's listing; size from `HEAD`, else from a one-byte range request.
- [x] **P2-7** Ranged reads that notice an ignored `Range` and stop; downloads streamed to a file, with
  free space checked first. *Beyond the Java client: a server that sends less than it was asked for is
  asked for the rest (it looked like the end of the file), and one that sends another range is an error.*
- [x] **P2-8** Storage discovery: mount the `StorageRoot` a description names, exactly as written; warn
  if it names only unknown versions; retry a typed URL with a trailing `/`. *Unlike in the Java client, a
  URL with nothing there is an error, rather than an empty mount.*

**Done when** the reading tests of `LWSClientTest`, `LWSClientUriTest`, `ContainerListingTest`,
`LinksTest` and `StorageDescriptionTest` pass (those for older drafts are not needed, see D4, and those
about the `MoveResource` capability wait for Phase 6).

### Phase 3: first mount (Windows, read-only)

- [x] **P3-1** VFS core, reading: handles, attribute cache (1.5 s), "no such name" answered from a recent
  listing (2 s; Explorer probes for `desktop.ini` constantly), expired entries swept. *Unlike in the Java
  client, a directory is listed at most once a second: PowerShell and `robocopy` had a small one fetched
  13 times within seconds.*
- [x] **P3-2** Port `ReadAhead`: 128 KiB, doubling to 4 MiB while sequential, reset by a seek. Serve very
  large reads directly.
- [x] **P3-3** WinFsp adapter: volume info, security descriptor, open, read, directory listing, with
  Create and Overwrite defined but refused. *Only the mounting user, the system and administrators have
  access, or others on the computer could use this user's credentials. What they may do is up
  to the server.*
- [x] **P3-4** Names on Windows. Show characters Windows forbids (`: * ? " < > | \`) as U+F0xx, as
  WinFsp's own FUSE layer does, so the two clients show the same names. Leave out names over 255 UTF-16
  units: `DirInfo::from_str` panics on them. Stay case-sensitive, as the Java mount is. *A test compares the
  mapping with WinFsp's own function. A `.` or space at the end of a name is mapped too, since programs
  could not open the file otherwise.*
- [x] **P3-5** Minimal command line: `lws-fuse mount <url> [mountpoint]`, anonymous or with a token from a
  file or `LWS_TOKEN`. Ctrl-C unmounts. Show WinFsp's copyright notice and link, which its licence
  exception requires in the interface and the docs.

**Done when** Explorer and PowerShell browse a mock storage, and hashing a 3 MB file takes about 7 `GET`s
(the Java client's figure).

### Phase 4: writing

- [x] **P4-1** Port `OpenFile`: a spooled copy per open file, shared by its handles; loaded on first
  modification, not at all after a truncate to zero; uploads send a snapshot, so a change made meanwhile
  stays pending. *The snapshot costs nothing: the copy itself is uploaded, and only a change made
  meanwhile has it copied first. Writing to a file that has vanished from the server is an error; the Java
  client goes on with an empty one.*
- [x] **P4-2** Conditional uploads: `If-Match` on a strong `ETag`; a `HEAD` for the `ETag` when a write's
  response has none. Keep the server's media type, and guess by extension only for new files. *Streamed
  from disk with a `Content-Length`. The time limit is on standing still, not on the whole upload.*
- [x] **P4-3** Create with `POST` and a `Slug` hint. Follow the name the server chose, and don't follow a
  `Location` on another origin. Without a `Location`, list the parent again to find the resource. *Since then a
  `PUT` is tried first, which keeps the name (section 6).*
- [x] **P4-4** Never lose data. A failed upload stays pending and is copied to `~/.lws/recovery/`; on a
  conflict the local version goes there and the mount shows the server's. Unmounting uploads what is left.
  *Beyond the Java client:*
  - *An upload that failed for now is tried again by itself, after 30 s at first and 15 min at most.*
  - *The copy is deleted once the upload has succeeded after all.*
  - *It gets its name only once it is complete, so that a part is not taken for all if the program is ended
    meanwhile. (Found in Phase 6, by running the tests under load.)*
  - *An upload that succeeded, but whose answer was lost, is recognized, and not taken for a conflict.*
  - *At unmount the copies are made before the uploads, as Windows may leave only seconds. A second Ctrl-C
    ends the wait.*
- [x] **P4-5** `mkdir`, delete, `rmdir` (refused if not empty), truncate by path (held back 2 s for the
  write that usually follows). Deleting an open file must not bring it back on close. *Any file that is
  empty when it is closed is held back so, which makes saving in VS Code or with `Set-Content` one upload
  instead of two. `rmdir` looks for itself first, in case a server deletes what is in a directory too.*
- [x] **P4-6** WinFsp: create, write, overwrite, set size, delete, flush. Upload in `Cleanup`, only for
  handles that wrote. `Cleanup` can't report errors, so P4-4 is the only safety net on Windows. *A program
  that flushes the file does learn of a failure. `winfsp_wrs` would crash when the whole drive is flushed,
  so `filesystem.rs` has a context of its own. Windows cannot be told that a deletion failed either: the
  file is simply still there, and the log says why.*
- [x] **P4-7** Not planned: Windows Defender opens each saved file some 15 times to read its first bytes,
  which was a request each time. The beginning of a file is now kept for 1.5 s, like its attributes: 4
  requests for a save instead of 19.

**Done when** `OpenFileTest` and the writing tests of `LWSFileSystemTest` pass against `core`, and on a
live mount Notepad, VS Code and PowerShell can save, with one upload per save.

*The tests guard this: of 69 deliberate breakages, 60 were caught at first, and all but one after the
missing tests were added. The last one showed a WinFsp setting to be useless, which is gone.*

*Checked on 2026-12-19 on `L:`, one upload per save: VS Code 1.106 itself, PowerShell, `cmd`, `robocopy`
and Explorer's copy engine. For Notepad only the sequence of calls that the classic one makes was tried,
not the program. The tests about renaming came with Phase 6; those about older drafts are not needed (D4).*

### Phase 5: Linux

- [x] **P5-1** `fuser` adapter with an inode table: lookup counts and `forget`, inodes that survive a
  rename and an unlink while open. Use the synchronous `Filesystem` trait and answer from tokio tasks, as
  in the spike: the async API has only been stable since 0.21.0, released 2026-12-18. *A file's number
  follows from its path, so it is the same the next time, which some programs rely on. A rename moves the
  numbers along (P6-4).*
- [x] **P5-2** The full set of operations. `flush` can return an upload's error to `close()`, so it must.
  Refuse `RENAME_EXCHANGE`; honor `RENAME_NOREPLACE`. *`rename` itself came with Phase 6. Extended
  attributes, links, locks across computers and devices are left out (section 8).*
- [x] **P5-3** Create a missing mount directory; unmount on SIGINT and SIGTERM; explain how to clear a
  stale mount with `fusermount3 -u`. *A directory that was created is removed again. The program also ends
  when someone else unmounts it. One that is not empty is refused.*
- [x] **P5-4** Live mount tests, on Linux and Windows, against `lws-mock`. *What holds on both systems
  is in `crates/lws-fuse/tests/mount.rs`, the rest in `windows.rs` and `linux.rs`.*
- [x] **P5-5** Not planned, found by the live tests: on Linux a program passes its open files on to those it
  starts, and each of them closes them.
  - *Closing a file waits for an upload that another close has started, and reports whether it succeeded.*
  - *After three uploads in this way, those that follow are spaced out, from 1 s to 1 min: a log written by
    300 commands is uploaded 4 times, not 300. The last close uploads the rest.*
  - *What is uploaded is the file as it was when it was closed, not what the next program has begun to
    write.*

**Done when** the same live test script passes on both systems. The Java client never had a verified
Linux mount.

*The tests guard this, too: of 33 deliberate breakages of the Linux adapter, 27 were caught at first. The
others led to better tests, and to the removal of two pieces of code that were not needed.*

*Checked on 2026-12-19 in WSL (Ubuntu 24.04, kernel 6.18) as an ordinary user: the shell, `cp`, `mv`, `rm`,
`tar`, `rsync`, `vim` and Python, with one upload per save. `git` and `sed -i` came with Phase 6. Not
tried: a desktop's file manager, and a kernel older than that. If programs still use a file when it is
unmounted, that takes 5 s, a limit within `fuser`.*

### Phase 6: rename and move

- [x] **P6-1** Move to another directory under the same name: patch the linkset's `up` link, if the
  storage's `MoveResource` capability covers it in a version we know. Re-read once on `412`; follow a
  server that gives the resource a new URI; copy if it refuses the move; `403` is an error. *If the answer
  is lost, the links tell whether it was moved. The patch is made here, not by `lws-client` (G6).*
- [x] **P6-2** Other renames: copy, then delete. Guess the media type again only if the old one was
  evidently guessed. *Beyond the Java client:*
  - *A file that takes the place of another gets that one's media type, if its own was guessed. Otherwise
    an editor that saves by renaming would change the type of a file with an unusual name.*
  - *The original is only deleted if it is still the version that was copied (`If-Match`).*
  - *If it cannot be deleted, the copy is deleted again, so that the file is not there twice: but only if
    the server has refused and the original is certainly still there.*
- [x] **P6-3** Directory copies: at most 1000 entries, else `EXDEV`. Delete the original entry by entry,
  never with `Depth: infinity`, which could remove members the listing didn't show. *Eight files at a time,
  and nothing is deleted before all is copied. If something cannot be copied, what was copied is deleted
  again; the Java client leaves it. `mv` copies a larger directory itself; on Windows, renaming one fails
  as if to another drive.*
- [x] **P6-4** Open files follow a rename, and a file replaced by one is never uploaded over it. *They can
  be read and written while it goes on. A file that the server has never had is not copied: its first
  upload goes to the new path. On Linux the inode numbers move along, and on Windows the open directories
  do.*

**Done when** the move and rename tests of `LWSClientTest` and `LWSFileSystemTest` pass, and Explorer can
rename a folder.

*The tests guard this: of 98 deliberate breakages, 89 were caught at first, and all but one after the tests
were improved. The last one drops a check that the Linux kernel makes itself.*

*Checked on 2026-12-19 with real programs. On `L:`, Explorer's own commands renamed a file, a folder and one
with 300 files (1.4 s against the mock), and moved a folder into another and a file off the drive;
PowerShell, `cmd`, `robocopy /MOVE`, .NET's `File.Replace` and `git` worked, too. In WSL: `mv`, `sed -i`,
`perl -i`, `vim` with a backup by renaming, `rsync`, Python, and `git` with `commit`, `merge`, `gc`, `fsck`
and `clone`. These were commands and not clicks: Explorer was driven through its scripting interface.*

### Phase 7: authentication and command line

- [x] **P7-1** Token from a file or `LWS_TOKEN`, sent only to the storage's origin (G9). No option takes a
  secret on the command line, unlike the Java client's `-Dlws.token`. *Done with P3-5.*
- [x] **P7-2** `--auth did-key` and `cid`: a new JWT for each exchange (G11). Read the Java client's key
  files (`~/.lws/did-key.jwk`, `cid.jwk`), so an identity carries over. Never overwrite a key file. *What
  `lws-client` lacks (G3 to G5) is in a layer around its token exchange, `auth/access.rs`.*
- [x] **P7-3** `--auth saml`, and `--auth-server` to accept only one authorization server. *The assertion is
  read again each time, so that the user can replace it.*
- [x] **P7-4** Owner-only files from the moment they exist (port `PrivateFiles`): mode `0600` on Linux, an
  ACL on Windows; replaced atomically. *A crate of its own, as the Windows part needs `unsafe`. On Windows
  the system and administrators have access, too. The recovery directory uses it as well.*
- [x] **P7-5** OpenID refresh tokens: discovery with the `issuer` check, ID token refresh, rotated tokens
  saved, and the ID token warnings of `OpenIdAuthProvider`. *Beyond the Java client: several mounts can share
  a login, as each waits until the others have saved the new refresh token. If somebody else logs in
  meanwhile, a mount does not go on as them.*
- [x] **P7-6** Browser login: PKCE, loopback redirect, `state` and `iss` checks, escaped messages, and only
  `https` (or loopback) URLs opened. Keep refresh tokens in our own file, so the two clients don't spend
  each other's rotated tokens. *`--no-browser` only shows the address. Ctrl-C ends the wait.*
- [x] **P7-7** Authentication failures become "permission denied", logged once and not per request. *An
  authorization server that fails is left alone for 10 s. If the storage cannot even be looked at without
  signing in, and that fails, it is not mounted. An option that would do nothing is an error.*
- [x] **P7-8** A table in the docs from each `-Dlws.*` property to its new option. *In
  `docs/java-client.md`; how to sign in is in `docs/signing-in.md`.*
- [x] **P7-9** Not planned, found by writing the tests: on a storage that everybody may read, the first upload
  failed, as nothing had been refused before it, and a streamed body cannot be sent again. Its own refusal
  now says where to sign in (this replaces the `HEAD` of G2).

**Done when** the matching tests in `auth/` pass, and did:key and browser logins work live against
`lws-server` and the local Keycloak (`D:\lws\SETUP.md`).

*The tests guard this: of 75 deliberate breakages, 68 were caught at first. The other 7 led
to better tests, and to the removal of two checks that were made twice.*

*Checked on 2026-12-19 on Windows, against copies of `lws-server` (`b7ae53a`, the drafts of 2026-12-18) and of
Keycloak 26.6, each with data of its own: with a key, with a login in the browser (whose form a script filled
in), with the login that was saved, and with `--auth-server`. Files were created, changed, renamed and deleted,
and looked up on the server. This was the first server other than the mock. SAML and `cid` were only tried
against the mock.*

### Phase 8: servers of older drafts (dropped)

*Dropped on 2026-12-20 (D4). What it would have taken is under Out of scope.*

### Phase 9: macOS (optional)

- [ ] **P9-1** Build and mount with `fuser`'s FSKit backend; check Finder's `._*` and `.DS_Store` files.

### Phase 10: release

- [x] **P10-1** Interop with real servers: `lws-server` first, then any server by other authors. The Java
  client was never tested against one (its C-10). *`lws-server`, and
  [`lwsd`](https://github.com/linkedwebstorage/lwsd) 0.0.7 by Melvin Carvalho: see below. Others
  that were found: his older `lws-server` of January 2026, and a plugin for an unreleased version of the
  Community Solid Server.*
- [x] **P10-2** Check that the tests guard the fixes: break each of the main ones and see a test fail
  (`cargo-mutants` could automate this). *Done by hand in each phase since the fourth, and here: 12 breakages
  of what is new, all but one caught; that one showed a check that was not needed.*
- [x] **P10-3** Fault tests: server killed during an upload, full disk, token expiring mid-transfer,
  several programs at once, a 5 GB file. *All as they should be, see below.*
- [x] **P10-4** README and usage guide, adapted from the Java client's `docs/usage.md`. *`README.md`
  and `docs`, which is also a site for GitHub Pages.*
- [x] **P10-5** Release binaries for Windows and Linux, with checksums and a third-party licence list.
  *`scripts/release.sh` builds them on either system. Each is one file that needs nothing but the
  filesystem driver: the Linux one is linked statically (musl), the Windows one has the C runtime in it. No paths
  of the computer that built them are left in them. The licence list has the licence files that each crate comes
  with. Nothing is signed, so Windows may warn of an unknown publisher. Since 2026-12-21 there is a package for
  Debian and Ubuntu, too, which `scripts/deb.sh` makes of the archive for Linux.*
- [x] **P10-6** Not planned, found by P10-1 and P10-3:
  - Both servers refuse to replace a file unless told which version (`428`). Saving over a file, and renaming
    onto one, as most editors save, failed on them. The client now asks for the version and names it.
  - When an upload had been refused, each program that only looked at the file started another one. Windows
    Defender looks at every new file once it is closed, so there were 50 a second, without end. Now only a change
    does, or closing the file after half a minute.
  - A storage whose root the user may not see was mounted, and then nothing worked in it. Now lws-fuse says so.

*Checked on 2026-12-19, on Windows 11 and on Ubuntu 24.04 in WSL, each time with a look at what a fresh mount
shows:*

- *Programs, on both servers: PowerShell, cmd, Explorer (scripted), robocopy, `File.Replace`, zip, VS Code, git;
  sed, perl, vim, Python, tar, rsync, git with branches, merges, `gc` and clones; 6 and 8 programs at once.
  Everything works that does not depend on a name the server changes (see Risks).*
- *Access rules (WAC) on `lws-server`: folders that can only be read, only be added to, changed, or not be seen.
  What is refused is reported, and nothing is lost: not when moving something out of or into such a folder, nor when
  renaming one with a member that is not shown.*
- *A server killed during an upload of 60 MB: uploaded by itself 30 s later. Transfers of 45 s with tokens for 35 s.
  No room in the directory for temporary files, a file too large for the server, and a full storage: the program
  gets the right error, and once there is room everything goes on.*
- *5 GB up and down again, to the mock on the same computer: 28 s and 44 s on Windows, 54 s and 49 s on Linux, with
  at most 30 MB of memory.*
- *WinFsp's lock (see Risks): renaming 10 MB at 2 MB/s took 9.9 s, for which everything else on the drive waited,
  even reads of open files. Uploads and downloads hold up nobody (60 ms at most). On Linux only new files in the same
  directory waited.*

*Not checked: SAML and `cid` against a real server, signing in to `lwsd`, moving files with Linux file managers,
Notepad, and a computer without WinFsp.*

---

## 6. After parity: where Rust could do better

Known limits of the Java client, with its TODO's IDs. Not needed for the first release.

- [x] **Recover after a crash.** Its spool files don't say which file they belong to, so a killed process
  loses the link. Record path, `ETag` and media type beside each, and offer them at the next mount.
  - *A journal in `.lws/recovery/.unsent` says what each local copy is: its path, what the server has to have, and
    whether the program that wrote it had closed it. It is there and not beside the copies, since others can write
    to the directory for temporary files. It is locked as long as its mount lasts.*
  - *The next mount, of whatever, puts what is left in `.lws/recovery`. What was closed gets a note there, and the next
    mount of the same URL uploads what has one, with the usual conditions. So it does with what could not be uploaded
    before an orderly end.*
  - *A file that was cleared before it was written has no `ETag`. Then the server's date has to be the same.*
  - *After a restart of the computer nothing is uploaded by itself that had not been saved in `.lws/recovery`: it may
    not have been on the disk yet.*
- [x] **Clear-then-write saves upload twice** (P2-R18): a short delay after close merges them. *Done in
  P4-5, for empty files only, so that it delays nothing else.*
- [x] **Keep the name that was asked for, if the server creates with `PUT`.** LWS defines creating as a `POST`, for
  which a name is only a hint, and `PUT` for what exists. But it lets a server create what a `PUT` does not find
  (w3c/lws-protocol#173), and `lws-server` does. There is no way for a server to say so. So:
  - *A new file or directory is tried with `PUT` and `If-None-Match: *`, which never overwrites anything. If that is
    refused, it is created with `POST` as before. A server that never creates with `PUT` is asked 3 times at most,
    and once if it answers `404`, `405` or `501`, as `lwsd` does.*
  - *What was created has to be in the right container, as its `up` link or the listing says. If not, it is deleted
    again: URLs need not mirror the hierarchy.*
  - *Names that end in `.acl`, `.acr`, `.meta` or `.desc` are only ever posted. With a `PUT`, copying a file called
    `notes.txt.acl` could change who has access to `notes.txt`.*
  - *The listing is still looked at first, since a file that was moved can have this name at another URL. So this
    makes creating many files no faster.*
  - *The tests guard this: of 47 deliberate breakages, 44 were caught at first, and the others after a test was
    added for each. Checked on 2026-12-19 with the programs and the access rules of P10-1: on `lws-server` all of
    them work now, vim's backups too, and only a name with a `%` is changed; on `lwsd` everything is as before.*
- [x] **Changing one byte of a large file sends all of it.** *Now only what has changed is sent, as a VCDIFF delta (RFC 3284)
  in a `PATCH`, if the server takes that (`storage/patching.rs`).*
  - *LWS only names a patch format for JSON, so this is looked for on each server: in the storage description, where
    Halcyon has a capability for it, or else in the `Accept-Patch` of an answer to `OPTIONS` (RFC 5789). The media type is
    the one that Halcyon goes by, `application/vcdiff`, as none is registered.*
  - *It is known which bytes a program has written (`vfs/changes.rs`), so nothing is compared, and the old content is not
    needed. What is not certain counts as changed.*
  - *A delta does not say what it was made from. So it is only sent with an `If-Match`, and each window has the checksum that
    `xdelta3` gives it. If the server has other bytes than were downloaded, it refuses it.*
  - *The server has to read and write the whole file all the same, and says nothing until then. So it has more time to
    answer. Whatever it refuses is uploaded whole.*
  - *It does not help if a program writes the file anew, as most editors do.*
  - *The tests guard this: of 78 deliberate breakages, 63 were caught at first, and 12 after more tests were added. One showed
    a rule that was not needed, one makes no difference, and one needs a disk that is full at the right moment. `xdelta3` has
    made the right file from each of 144 patches. Checked on 2026-12-20 with Halcyon, on Windows and Linux: files of 60 MB, a
    database, JSON and Turtle, in storages of all three kinds.*
- [x] **On Windows, changes through mapped memory did not always arrive.** Windows reads and writes them through the handle
  with which it first had the file in memory, which is mostly one that was closed long ago. If others had changed the file
  since, such changes were made to the older version. That was a conflict, so they ended up in the recovery directory. *As
  long as there is any handle on a file, closed or not, there is only one state for it now, which follows the file when it
  is renamed. What is written through a closed handle is uploaded by itself, as Windows may never say that it is done.*
  - *Windows also kept what it had in memory of a closed file. With the next change it would have written that back, over
    what another computer had changed since. WinFsp has a setting to write everything out and drop it when a file is closed
    (`FlushAndPurgeOnCleanup`), and that is on now.*
  - *What a program changes in memory after a conflict is refused, until somebody opens the file again. Before, it was lost
    without a word.*
  - *The tests guard this: of 38 deliberate breakages, 24 were caught at first, and 11 after more tests were added. Two showed
    rules that were not needed, and one needs two threads at the right moment. A test on a real drive fails without the one
    state for a file, and without the setting.*
- [x] **The first change downloaded the whole file,** although a patch does not need the rest of it. *From 8 MiB on, the local
  copy begins with nothing but gaps now, if the server takes patches and gives a strong `ETag` (`vfs/partial.rs`). What a
  program reads is fetched, and has to be of the version that the copy is based on.*
  - *What is missing must never be taken for zeros. If the server does not take a patch after all, the copy is completed
    first. A file that is renamed is downloaded, as before. The journal and the notes of copies in the recovery directory
    say what is missing in them, so the next run can go on with them.*
  - *A window of a delta has no checksum if something of it is missing here. The `ETag` still tells the version.*
  - *After a conflict, the copy in the recovery directory cannot be completed, as the server does not have that version any
    more. It is called `.partial` then. That is the price, and why smaller files are still downloaded.*
  - *The tests guard this: of 69 deliberate breakages, 50 were caught at first, and 16 after more tests were added. One showed
    a rule that was not needed, and two make no difference but for time.*
  - *One byte in a file of 1 GB, on a Halcyon on the same computer, until the file is closed: 1.7 s instead of 12 s on Linux,
    and 1.2 s instead of 22 s on Windows. Checked on 2026-12-20 with Halcyon, on both systems and in storages of all three
    kinds: files of 60 MB, also changed in mapped memory, a database, JSON and Turtle. None was downloaded whole.*
- [x] **Weak `ETag`s** (C-26): fall back to `If-Unmodified-Since`, and use `If-Range` for reads. *Where there is no strong
  `ETag`, a change of a file, and its deletion after a rename, now carries the date of the version that it replaces
  (`If-Unmodified-Since`). Before, it overwrote whatever was there. The answers to changes say the date of the new
  version, or else it is asked for.*
  - *A date has whole seconds, so a change by somebody else in the same second is not noticed. Both `lws-server` and
    Halcyon compare dates in that way. As before, the server is asked first whether it still has that date, in case it
    does not look at the header.*
  - *`If-Range` would not help with reads: a client must not send a weak `ETag` in it, and a date only if it is
    certain. But each answer says which version it is of. So what is read ahead of one open file is compared with what
    was read first: by the `ETag`, weak or not, or else by the date. If somebody else has replaced the file meanwhile, the
    program gets an error, rather than the beginning of one version and the end of another. That was so for strong
    `ETag`s, too, and for a single read that the server answers in pieces. A rename does not count, as the copy is another
    resource.*
  - *The beginning of a file is kept for a moment for the next program that reads it. Once a read has found that the file
    has changed, that is forgotten, as it is of the version before. Without that, a program that opened the file again at
    once got the error, too: found on Halcyon.*
  - *The tests guard this: of 29 deliberate breakages, 13 were caught at first, and 12 after more tests were added. Three
    make no difference with the servers there are: patches need a strong `ETag` anyway, the mock always sends a date
    with one, and the weak and the strong form of the same one only come together behind a proxy that compresses. One
    showed a rule that was not needed. The tests for this also found that a test could take a copy in the recovery
    directory for complete before it was.*
  - *Checked on 2026-12-20 with Halcyon, on Windows and Linux: a program reads the beginning of a file of 8 MB, another
    client replaces it, and what the program reads after that is refused ("Stale file handle" on Linux). Opened again, it
    is the new one. The servers at hand all send strong `ETag`s, so the dates were only tried with the mock.*
- [x] **Two members with the same name** (C-25) show as one. *Now the others are shown with a number, such as
  `x (2).txt` (`tell_apart` in `storage/navigation.rs`). Where URLs need not follow the folders, two members of a
  container can end in the same name, and a server can have a file and a container of the same name.*
  - *The one keeps the name where URLs that follow the folders would have it, or else the one whose URL comes first. The
    others are numbered in the order of their URLs, so each has the same name each time, as long as nothing of that name
    comes or goes. A number that something else has is skipped, as is a name that something was given (section 6).*
  - *A program can read, change, rename and delete each under its own name. Once one of them is gone, the other has the
    name.*
  - *A URL that ends in more than one `/` has the name of the segment before them; before, it was not shown. One without
    any is the root of the server, which no storage has in it.*
  - *What is listed twice, on two pages for example, is one.*
  - *The tests guard this: of 7 deliberate breakages, all were caught.*
- [x] **Copies lose the linkset's links** (C-24), and so do renamed files. *What is renamed keeps the links now that
  clients have made, with what they are about, their attributes and the types (`storage/links.rs`). Links between
  things that are renamed together lead to the new places.*
  - *They are added with a patch of the copy's linkset, not sent with the creating `POST`: a link about a part of a file
    needs its URL, which is not known by then, and a `PUT` takes none.*
  - *The original is only deleted after that. If it fails for now, it stays, or is tried again in the background. What
    the server refuses, or leaves out without saying so, is saved in the recovery directory as a linkset.*
  - *Without links, a file costs no request more on a server of the draft of 14 December 2026, which has all links in
    the headers. On others, such as `lwsd`, it costs one.*
  - *A server can have more links of its own than LWS defines. Those that something new has already are left to it.*
  - *What programs such as `cp` copy themselves has no links: lws-fuse only sees a new file being written.*
  - *The tests guard this: of 77 deliberate breakages, 61 were caught at first, and all but one after more tests
    were added. That one cannot happen: the URLs that it looks up are known by then. Checked on 2026-12-19 with
    `lws-server` and `lwsd`.*
- [x] **Renamed files lose their description** (`describedby`, RDF that clients write), and everything in a renamed
  directory does, too. *Now what it says is added to that of the copy, and is about the new URL
  (`storage/descriptions.rs`). LWS has no rename, but a move leaves such metadata as it is, and deleting a file
  deletes its description.*
  - *It is read and written as Turtle, which each server has to offer, with `oxttl` and `oxrdf`. They are from
    Oxigraph, and need Rust 1.87, as this does.*
  - *The original is only deleted after the new one was read again. What the server refuses or leaves out is saved in
    the recovery directory, and so is what is not valid Turtle.*
  - *It costs one request for each file, as nothing in the headers says whether there is something in it. On servers of
    earlier drafts it costs none.*
  - *There, clients have used `describedby` for schemas, say, which many files can share. Such a link is copied like the
    others. Nothing is written to a description if it is not certain that it is one: the server has to have given one to
    something new, or it has to say itself what it is about.*
  - *LWS allows RDF to be its own description. Then there is nothing to do, and it is never overwritten with one.*
  - *The tests guard this: of 63 deliberate breakages, 57 were caught at first, and 5 after more tests were added. The
    last one showed a condition that was not needed. Checked on 2026-12-20 with `lws-server`, on Windows and Linux.*
- [x] **Some editors lose links and descriptions when they save.** vim renames the old file to a backup, which has
  them then, writes a new file, and deletes the backup. *Now the new file is given them (`vfs/backups.rs`).*
  - *That is done when the backup is deleted, if a new file has come to the old name right after the rename, and the
    deletion right after that was uploaded: 10 s at most each. Vim with `backup`, and Emacs, keep the backup. So if it
    is called like one, the new file gets them as soon as it is uploaded.*
  - *A file that is only renamed keeps them for itself, also if there is another with the old name later.*
  - *If it fails for now, the backup is not deleted. A file that has neither links nor a description costs nothing.*
  - *Programs of Git for Windows and Cygwin cannot rename anything directly in the top folder of a storage that is
    mounted into a folder: they get the volume of what does not exist yet from the drive around it, and give up with
    `EXDEV` before asking. They copy then. With a drive letter, or in the folders below, they can.*
  - *The tests for this showed that a new file could not have the name of one that the server had moved, if the
    server leads requests for the old URL to the new one (`301`). Now it is created with a `POST` then.*
  - *The tests guard this: of 35 deliberate breakages, 26 were caught at first, and 8 after more tests were added. The
    other one showed a condition that was not needed. Checked on 2026-12-20 with vim on Windows and Linux, as it is,
    with `backup`, and with `backupdir`. Emacs was not at hand.*
- [x] **Renamed files lose access rules of their own,** and have those of their directory then, so that others may be able
  to read what they could not read before. *Now they are not renamed, nor is a directory with such a thing in it
  (`storage/rules.rs`), unless the user wants that (`--lose-access-rules`). Then it is only logged.*
  - *LWS does not say how access rules are read. On servers with Web Access Control a `rel="acl"` link leads to them. It is
    always there, and leads to a `404` if there are none. So that has to be asked for.*
  - *It is found out before anything is copied, which costs two requests for each file, and one for each directory. On
    servers without such links it costs none. If a server only shows the link where there are rules, it is seen when the
    file is read, and before it is uploaded.*
  - *If the user may not see the rules, it is renamed, and that is logged once. Otherwise those who may write in somebody
    else's directory could not rename anything there.*
  - *What the server moves keeps its rules, and what is replaced, too.*
  - *Programs such as vim copy what they may not rename, and delete the original. So if there is something at the new path
    by then, deleting it is refused once. vim does not mind, and writes to the file that is still there.*
  - *The tests guard this: of 48 deliberate breakages, 40 were caught at first, and 7 after more tests were added. The
    last one showed a comparison that was not needed. Checked on 2026-12-20 with `lws-server` and its access rules, on
    Windows and Linux: renaming, moving, two vims, `sed -i`, Python, PowerShell and `File.Replace`.*
- [x] **Copy access rules, instead of refusing to rename.** The server can send them as N-Triples, in which the old URLs are
  easy to find. To expose nothing, the copy has to be created empty, then get the rules, and only then the content.
  Nothing in LWS says that a server takes them like that, so it would only be for Web Access Control. *Now a copy is
  given the rules of the original, with what they say about the original and about its rules said about the copy and
  its own (`give_rules` in `storage/rules.rs`). A file is created empty, gets them, and only then its content. A
  directory gets them before anything is created in it.*
  - *They are read before anything is copied, as N-Triples or Turtle, which costs a request more for each thing that
    has some. Only those of Web Access Control are copied: rules of the type `acl:Authorization`, and nothing of Access
    Control Policies. Others are refused as before, with the reason.*
  - *What the server has then is read again, and has to say what was sent. If the server does not take them, or does
    not show where the copy's rules would be, the empty copy is deleted again, and nothing is renamed. With
    `--lose-access-rules` it is, without them.*
  - *They replace whatever the copy has, also where a file replaces another: with `If-Match`, or `If-None-Match: *`
    where it has none, as `lws-server` wants to be told.*
  - *Some async functions are boxed now. The steps for the rules made each rename take so much more of the stack that a
    test thread of 2 MiB overflowed in a build for debugging.*
  - *The tests guard this: of 18 deliberate breakages, 16 were caught. One showed a check of the media type that was
    not needed, and one needs somebody else to give the copy rules at the same moment.*
  - *Checked on 2026-12-20 with `lws-server` in its mode for Web Access Control, on Windows: a file, a file that
    replaced another, and a directory with rules for what is in it and a file below with rules of its own. Each copy had
    the rules about itself, and what had none still had none. Git for Windows renames nothing in the top folder of a
    mount in a folder (see above): it copies, and that loses them, as lws-fuse does not see a rename then.*
- [x] **The date of a directory is late:** it comes from a listing that is kept for 2 s, so what is created in the
  directory changes its date only then. If `tar` reads it meanwhile, it says "file changed as we read it" and ends
  with 1, although the archive is complete. Reading the listing again each time would make creating many files slow.
  *Now, once this program has created, deleted or moved something in a directory, or noted names in it, its date is
  asked for again (`HEAD`) when a program next looks at it, and only then (`date_of` in `storage/navigation.rs`). A
  listing that is read after the change has it, too.*
  - *Dates have whole seconds now, as in the headers. `lws-server` lists them with fractions, so the same date would
    change when it came from the other place.*
  - *Where the listing has no date, a directory has the time of the mount, which never changes, and nothing is asked.
    Where the headers have none, the listing is read again.*
  - *On Linux the kernel does not check permissions any more (`default_permissions`). The modes say nothing that the
    server does not decide, and nobody else can use the mount. With it, the kernel asked for the attributes of a
    directory after each file that was created in it, and each took a request: writing 300 files on `lws-server` took
    twice as long. On Windows the directory is opened, and who may use it is checked, before each file that is created
    in it. That is answered without the date now (`Vfs::look_up`).*
  - *The tests guard this: of 18 deliberate breakages, 16 were caught at first, and one after a test was added. The
    other keeps what is noted about directories that are forgotten, which costs memory, and a request now and then.*
  - *Checked on 2026-12-20 with `lws-server`, in WSL: `tar` of a directory right after 300 files were written into it
    said "file changed as we read it" in 2 of 5 rounds before, and in none after. Writing 300 files takes as long as
    before, on Linux and on Windows, within what the server varies.*
- [x] **Creating many files in one directory is slow:** before each, the whole directory is listed, to see
  whether the name is taken. *What is created, replaced, deleted or moved here is now changed in the listing that is
  kept for 2 s, too, so that it need not be read again for that. Only the size is asked
  for, as servers can store something else than they were sent: `lws-server` writes RDF in its own way. With 1000
  files and the mock, on Linux `cp -r` takes 1.4 s instead of 5.3 s, and `mv` 2.2 s instead of 7.2 s. On Windows
  robocopy takes 1.7 s instead of 7.1 s, and moving them 3.5 s instead of 9.0 s.*
- [x] **Remember the name that was asked for,** on servers that only create with `POST`. Programs look for a file
  under the name they gave it, and fail if the server has chosen another. *Now the mount shows the names that were
  asked for, after the next mount, too, and on other computers. A directory in which the server has chosen others has a
  document with them, `lws-fuse-names.json`, to which its linkset leads (`storage/names.rs`).*
  - *Not in the linkset itself: all of it goes with each answer about the directory as headers, of which `lws-server`
    takes 2 KiB, and `lwsd` keeps no titles. Nor in the linksets of the files, which would have to be read one by one.*
  - *The listing tells the document by its media type, `application/x.lws-fuse.names+json`, so a directory without one
    costs no request more. With one it costs one, and on servers of drafts before 14 December 2026 two, for the linkset.*
  - *It only counts if the linkset of the directory leads to it. Otherwise anybody who may only add files could have the
    files of others look like something else. Where the user may not change the links, the names last as long as the
    mount, and lws-fuse says so.*
  - *It is written two seconds after a change, so that the names of what programs only need for a moment, such as vim's
    swap files, are never noted. Two computers merge their names, and the first to note one has it. What has the name of
    the server keeps it: a name is only given if nothing is shown under it.*
  - *A rename to the name that the server has given copies nothing: only the other name goes.*
  - *The tests for this found two faults. A directory renamed in that way left its names behind. And in a build for
    debugging, saving a file on a server that wants a token and gives other names took more than the 1 MiB of stack that
    the threads of WinFsp have: the program ended. Now they, the main thread and those of tokio have 8 MiB, which is only
    taken as it is used.*
  - *The tests guard this: of 60 deliberate breakages, 45 were caught at first, and 7 after more tests were added. Six make
    no difference but for a request now and then, one needs two clients at the same moment and a linkset without an
    `ETag`, and one showed a rule that was not needed.*
  - *Checked on 2026-12-20 with the programs of P10-1 on Windows and Linux. On `lwsd`, where 7 steps failed before (vim,
    rsync, git, `rm -r`, and a name that begins with a dot), none fails now. On Halcyon none does either: in a storage
    whose URLs follow the folders, and on Linux in one that names everything after a number of its own. A fresh mount
    showed the same each time.*
- [x] **Renaming without holding up the drive** on Windows: answer at once, and copy in the background. Failures
  could then only be logged.
  - *A rename that is done within a second is as before, with its errors. Only then is it answered, and looks done:
    the new path leads to the original until that is copied, and then to the copy (`vfs/renames.rs`).*
  - *Files can be read, changed and created in it meanwhile. Uploads wait until it is copied. What needs the old name,
    or would change what is being copied, waits for the end, and then the drive waits with it, as before.*
  - *Renames that have nothing to do with each other do not wait for each other any more.*
  - *What fails for now is tried again, since nobody can be told. What the server refuses has its old name again.*
  - *The rename of 900 files on `lws-server` was answered after 1.0 s. Meanwhile another program could read, write and
    list on the drive, and waited 1.1 s at most.*
  - *A directory that was read just when such a rename ended could show the old name once more, next to the new one. It is
    read again now if the renames have changed meanwhile. Found on 2026-12-20, as a test failed now and then: 22 of 400
    times under load before that, and never in 400 times after it.*
- [x] **ID tokens can be replayed by a malicious authorization server** (C-23): pin the first one used. *An ID
  token or a SAML assertion now goes to the first authorization server that a storage names, and to others only if the
  user names them with `--auth-server` (`auth/recipients.rs`). Which have had them is noted in
  `.lws/authorization-servers.json`, for all mounts.*
  - *By credential, not by storage: the ID tokens of a provider for a client id, and the assertions in one file. Any
    storage can name any authorization server, so pinning one for each storage would not keep a new storage from
    getting them for another.*
  - *A server that has had them gets them again, so `--auth-server` adds one for good. Of several that a storage
    names, it is the one that has had them.*
  - *Two mounts that sign in for the first time at once wait for each other, so that only one server gets them.*
  - *A damaged file is not taken for an empty one, as any server could then get them. It is an error before the
    user logs in.*
  - *What a key signs names the authorization server that it is for, so that is not affected.*
  - *The tests guard this: of 12 deliberate breakages, 11 were caught at first, and the other after a test was added.*

*The tests guard what was done here on 2026-12-19 (recovery, listings and renames): of 118 deliberate breakages, 84 were
caught at first, and all but three after tests had been added. Those three remove safeguards against things that happen
at the same time, which no test can bring about for sure. With `lws-server`, lws-fuse was also killed on both systems
while it uploaded 60 MB, with another file still open: the next mount uploaded the one and saved the other.*

## 7. Risks

- **The drafts change often:** four commits between 14 and 18 December alone. Pinning `lws-client` makes
  each update deliberate; following one means updating it there, then the pin and the mock here.
- **`winfsp_wrs` changes slowly** (last release January 2026), and brings in two unmaintained crates:
  `chrono`, to convert file times, and `registry`, at build time only. Neither has a known vulnerability;
  `deny.toml` ignores exactly those two notices. Only `adapter/winfsp.rs` uses it, so replacing it stays a
  contained job.
- **WinFsp locks the whole drive** during a rename, and while a file is created or deleted. A rename is answered within
  a second, whatever it takes (section 6). But if a program goes on with the old name at once, that has to wait, and the
  drive with it.
- **Servers change names** of what is created with `POST`. `lws-server` and `lwsd` replace all but the simplest
  characters, and neither decodes the percent-encoding that `Slug` has for the others (RFC 5023, 9.7.1): `é`
  becomes `C3-A9` or `C3A9`. `lwsd` also allows no name that begins with a dot, and Halcyon none at all in its opaque
  storages. `lws-server` keeps names with `PUT`, but for those with a `%`. The drafts do not mention `Slug` any more.
  lws-fuse shows the names that were given all the same, and notes them in a document in the directory (section 6).
  Other clients see the server's names, and that document.
- **Only two servers were tried,** and one of them has the same author as this client.

## 8. Out of scope

Notifications, type index and search, access requests and grants, extended attributes, symbolic links,
file locks, real permissions or ownership, and quotas. `lws-client` covers the first three for
programs that need them.

Servers of older drafts (D4, once Phase 8). If one turns up that people use, this is what it would take, with the
remaining Java tests and the mock in its older modes to show it works:

- Turtle listings with paging in the body (`oxttl`). Creating with `PUT` is already done (section 6).
- Retrying a refused `resource` (`invalid_target`) with the storage; the `id-token` spelling; and authorization
  server metadata in the two places the Java client tries besides the one of RFC 8414.
- Sending the credential directly to servers without an LWS challenge, including client credentials and DPoP.
  Never to an origin that has sent an LWS challenge: no downgrades. That includes the challenge of the drafts
  before 19 October 2026, which `lws-client` follows even if the origin has sent a newer one.
