---
title: When something does not work
nav_order: 5
description: What the messages of lws-fuse and of your programs mean, and what to do.
---

# When something does not work

Look at the terminal where lws-fuse is running. A program only learns that something has failed, but lws-fuse says why.
To have it say more, set the variable `RUST_LOG`:

```
RUST_LOG=debug lws-fuse mount https://storage.example/alice/
```

In PowerShell:

```
$env:RUST_LOG = 'debug'
lws-fuse mount https://storage.example/alice/
```

## It does not mount

| What lws-fuse says | What to do |
|---|---|
| WinFsp is not installed | [Install it](installing.md#the-filesystem-driver) |
| Mounting needs … `fusermount3` | Install the package `fuse3` |
| cannot mount at …: It has to be a drive letter that is free, or a directory that does not exist yet | On Windows the directory must *not* be there, but the one that it is in |
| cannot mount at …: the directory is not empty | On Linux take an empty one, or one that does not exist yet |
| something was mounted at … whose program has ended without unmounting it | Run `fusermount3 -u` on it, as it says, and try again |
| mounting over filesystem type 0x01021997 is forbidden | In WSL, the mount point cannot be on a disk of Windows (`/mnt/c`, for example). Take a directory of Linux, such as `~/storage` |
| No CA certificates were loaded from the system | lws-fuse goes by the certificates that your system trusts, and there are none. Install the package `ca-certificates` |
| not found: GET … returned 404 Not Found | There is nothing at this address. Use it as the server writes it |
| the storage has no …, or you may not see it | You are signed in as somebody who has no right to read the root of it. If you have access to a container in it, mount that |
| the storage description … cannot be used | The server describes the storage in a way that LWS does not have |

## It mounts, but nothing can be used

| What lws-fuse says | What it means |
|---|---|
| Could not check whether … is a storage description …; taking it for a container | The server could not be reached. The storage is mounted all the same, in case that passes, but until then programs get an error. Look at the address, and at what is in the brackets |
| … does not let everybody do everything, and you have not signed in | Say who you are, with [`--auth`](signing-in.md) |
| invalid peer certificate | Your computer does not trust the server's certificate. lws-fuse goes by the certificates that your system trusts, so that is where one of your own has to be added |
| The storage implements …, not LWS 1.0 | It follows a version of LWS that lws-fuse does not know. Some things may fail |

If you have to use a proxy, lws-fuse takes it from the variables `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY`.

## Signing in

| What lws-fuse says | What to do |
|---|---|
| The server does not accept the access token | It is over, or for another storage. Get a new one, and mount the storage again |
| Cannot sign in to …: … | The authorization server has refused you, for the reason that follows. If you have a key, does it know the identity that lws-fuse has shown? |
| … wants to know who you are, but names no authorization server to sign in at | The server does not follow the LWS drafts here. It may take an access token that you get in another way |
| the ID tokens … are not given to … | The storage names another authorization server than the one that has had them. [Read this](signing-in.md#which-authorization-servers-get-an-id-token-or-assertion) before you name it with `--auth-server` |
| the login at … failed: nobody has logged in | That has to be done within 5 minutes |
| … Perhaps it allows no login that lasts | Try `--scope openid` |
| The ID token … LWS wants it otherwise | The provider is not set up as LWS wants it. If you are refused, this is probably why |
| the key in … cannot be used | The file is damaged, or not a private key. lws-fuse does not replace it, as with another key you would be somebody else |

If a sign-in that worked does not any more, the login may be over: mount the storage again, perhaps with
`--log-in-again`.

## What programs say

| On Linux | On Windows | What it may be |
|---|---|---|
| Permission denied | Access is denied | You are not signed in, or have no right to do that. Or it would [lose access rules](renaming.md#what-has-access-rules-of-its-own). What lws-fuse says tells which |
| Input/output error | The request could not be performed because of an I/O device error | The server cannot be reached, has failed, or has answered something that makes no sense |
| Stale file handle | The volume for a file has been externally altered so that the opened file is no longer valid | Somebody else has changed the file: while you changed it, and your version is in the [recovery directory](recovery.md), or while a program read it, which can open it again |
| File too large | The file size exceeds the limit allowed and cannot be saved | Larger than the server accepts |
| No space left on device | There is not enough space on the disk | The storage is full, or this computer is: large files are first put in its directory for temporary files |
| Resource temporarily unavailable | The requested resource is in use | The server has too much to do. Try again later |
| Invalid cross-device link | The system cannot move the file to a different disk drive | The directory has [too much in it](renaming.md#directories) to be renamed |
| Function not implemented | The request is not supported | The server cannot do this |
| Operation not permitted | | You have tried to create a link. [There are none](using-it.md#what-there-is-not) |
| Transport endpoint is not connected | | lws-fuse was killed. Run `fusermount3 -u` on the mount point |

## Something looks wrong

| What you see | Why |
|---|---|
| A file has another name on the server, or in the browser | [The server chose it](names.md#when-the-server-chooses-another-name) |
| There is a file `lws-fuse-names.json` that you did not create | It has the names that the server did not take |
| `notes (2).txt`, which nobody has created | The folder has [two things of the same name](names.md#two-of-the-same-name) |
| A file that you have saved has another content | The server [stores RDF as data](using-it.md#what-there-is-not) |
| A change of somebody else does not show yet | It takes [a few seconds](using-it.md#how-up-to-date-it-is) |
| Your change is not on the server | The program may still have the file open. Otherwise see [When something cannot be saved](recovery.md) |

## If that does not help

[Open an issue](https://github.com/ebremer/lws-fuse-rs/issues), with what lws-fuse says when `RUST_LOG=debug` is set, its
version (`lws-fuse --version`), and what server it is. Secrets are never logged, but addresses and the names of files are.
Take out what others should not see.
