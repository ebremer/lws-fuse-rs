---
title: How it works
nav_order: 8
description: How lws-fuse is put together, and how paths, reading, saving and signing in work.
---

# How it works

This is for those who want to change lws-fuse, or to know what it does. To use it, you need none of this.
[TODO.md](https://github.com/ebremer/lws-fuse-rs/blob/main/TODO.md) has the plan, each decision with its reasons, and what
was checked how.

## The parts

```
 programs ── kernel ─┬─ WinFsp ── adapter/winfsp   (winfsp_wrs, by path)   ─┐
                     └─ FUSE ──── adapter/fuse     (fuser, by inode)       ─┤
                                                                            ▼
 lws-fuse-core   vfs/      open files, local copies, reading ahead, renames, recovery
                 storage/  paths and URLs, listings, retries, conditional changes, moves
                 auth/     credentials, logging in, access tokens
                                                                            ▼
 lws-client      HTTP, what LWS defines, exchanging tokens
```

| Crate | What it is |
|---|---|
| `crates/lws-fuse` | The program: the options, the two adapters, and how it ends |
| `crates/lws-fuse-core` | Everything that the filesystem does, without any driver |
| `crates/private-files` | Files that only the user can read, from the moment they exist |
| `crates/lws-mock` | A server and an OpenID provider for the tests |
| [`lws-client`](https://github.com/ebremer/lws-client) | The LWS protocol. A repository of its own, of which one commit is used |

Some rules follow from this:

- **What the filesystem does is in the core.** An adapter only translates types and error codes. So nearly everything can
  be tested without a driver.
- **The core has no `unsafe` code.** Only the adapters and `private-files` do.
- **No bug may end the mount.** A panic in one operation is an I/O error for the program that asked, and the rest goes on.
- **Failures have a kind,** which each adapter translates into [what programs see](reference.md#errors).

## From a path to a URL

In LWS the server chooses the URLs, and they need not follow the folders. So lws-fuse never makes a URL from a path if it
can avoid it. It begins at the root of the storage, reads the listing of each container on the way, and looks for the
member with the right name there. The listings are kept for two seconds, and changed along with what is created or deleted
here, so that not every operation reads them again.

Only if a listing is forbidden, the usual URL is tried: what is in a folder that you may not list can still be opened if
you know its name.

A listing only counts for what is on the same server. It cannot lead lws-fuse, and your access token, anywhere else.

## Reading

A program mostly reads a file in small pieces. lws-fuse fetches more than is asked for: 128 KiB at first, and twice as much
each time as long as the program goes on where it was, up to 4 MiB. All that is read of an open file has to be of one
version. If somebody replaces the file meanwhile, the program gets an error.

## Saving

1. The first change to a file makes a local copy, in the directory for temporary files. Of a large one it begins
   [with gaps](using-it.md#large-files), if the server takes patches, and only what is read is fetched.
2. A journal in `.lws/recovery/.unsent` says what each copy is: its path, which version it is based on, and whether the
   program has closed it. So nothing is lost if lws-fuse is killed.
3. When the program closes the file, it is uploaded, on the condition that the server still has that version (`If-Match`,
   or `If-Unmodified-Since`). A new file is only created if there is none.
4. If that fails for now, it is tried again later. If somebody else was faster, the local version goes to the
   [recovery directory](recovery.md).

A program can go on writing during an upload. What is uploaded is the file as it was when it was closed.

## Renaming

Moving something to another directory under the same name is a change of the link `up` in its linkset, if the server has the
capability `MoveResource`. Everything else is a copy: the new file is created, with its access rules before its content, then
it gets the links and the description, and only then the original is deleted, if it is still the same version. Directories
are deleted piece by piece, so that nothing goes that the server did not list.

On Windows a rename that takes longer than a second [goes on in the background](renaming.md#while-it-takes-long).

## Signing in

The first request goes without a token. If the storage refuses it, its answer names an authorization server and a realm.
There lws-fuse exchanges your credential for an access token for this realm, and sends the request again. The token is used
until shortly before it is over. One that is refused although it is new is not replaced, since you are simply not allowed to
do this.

A credential that you sign with your own key is made for one authorization server, and is used once. ID tokens and SAML
assertions are not, so lws-fuse is
[careful with whom it gives them to](signing-in.md#which-authorization-servers-get-an-id-token-or-assertion).
