---
title: Home
nav_order: 1
permalink: /
description: lws-fuse mounts a W3C Linked Web Storage (LWS) as a local drive, on Windows and Linux.
---

# lws-fuse

Mounts a [W3C Linked Web Storage](https://w3c.github.io/lws-protocol/lws10-core/) (LWS) as a local drive, so that any
program can use the files in it: Explorer, `ls`, an editor, `git`.
{: .fs-6 .fw-300 }

[Install it](installing.md){: .btn .btn-primary .fs-5 .mb-4 .mb-md-0 .mr-2 }
[View on GitHub](https://github.com/ebremer/lws-fuse-rs){: .btn .fs-5 .mb-4 .mb-md-0 }

---

lws-fuse is one program, for Windows and Linux. Besides it you only need a filesystem driver. It follows the LWS drafts
of 18 December 2026.

## In short

1. [Install](installing.md) a filesystem driver, [WinFsp](https://winfsp.dev/) on Windows or FUSE 3 on Linux, and
   lws-fuse.
2. Mount your storage, with its address:

   ```
   lws-fuse mount https://storage.example/alice/
   ```

   It is the drive `L:` on Windows then, and on Linux the directory `/tmp/lws`. To have it somewhere else, say where:

   ```
   lws-fuse mount https://storage.example/alice/ S:
   lws-fuse mount https://storage.example/alice/ ~/storage
   ```

3. Most storages want to know who you are. This opens your browser to log in, and the second line uses a key of your
   own, which is created if you have none:

   ```
   lws-fuse mount https://storage.example/alice/ --auth openid --issuer https://op.example --client-id https://app.example/client.json
   lws-fuse mount https://storage.example/alice/ --auth did-key
   ```

   [Signing in](signing-in.md) has the details, and the other ways.

4. Ctrl-C unmounts it, after everything has been uploaded.

## What to know

- **Files are uploaded when they are closed.** If the server takes patches, only what has changed in a
  [large file](using-it.md#large-files) is sent, and only what is read of it is downloaded.
- **Nothing is lost quietly.** If a file cannot be uploaded, or somebody else has changed it meanwhile, your version is
  [saved on your computer](recovery.md), and the log says so. What could not be uploaded before the end, even if
  lws-fuse was killed, is uploaded the next time.
- **Files keep the [names](names.md) you give them,** also on servers that call them something else.
- **A new name means a copy.** LWS cannot rename, so the file is [copied and the original deleted](renaming.md). Its
  links, its description and its access rules go with it, where the server lets them.
- **There are no permissions, links or locks.** What you may do is up to the server.

## Where to go from here

| You want to | Read |
|---|---|
| get it running | [Installing](installing.md) |
| tell the storage who you are | [Signing in](signing-in.md) |
| know what happens on the server when you save, copy or list | [Using a mounted storage](using-it.md) |
| know why a file has another name in the browser | [Names](names.md) |
| rename or move something, perhaps with access rules of its own | [Renaming and moving](renaming.md) |
| get back what was not uploaded | [When something cannot be saved](recovery.md) |
| find out what an error means | [When something does not work](troubleshooting.md) |
| look up an option, a variable or a limit | [Reference](reference.md) |
| know what a server should offer, and which ones were tried | [Servers](servers.md) |
| change lws-fuse | [How it works](how-it-works.md) and [Building it](building.md) |
| replace the Java client | [Coming from the Java client](java-client.md) |

## How far it is

- **Windows and Linux** work, on 64-bit PCs (x86-64). macOS is not supported.
- It was tried with [three servers](servers.md#which-were-tried): `lws-server`, `lwsd` and Halcyon.
- Signing in with a key and with an OpenID account were tried with a real server. An identity in a document of your own
  (`--auth cid`) and SAML were only tried with the one that the tests use.
- The LWS drafts still change. Servers of older drafts are not supported, but the
  [Java client](https://github.com/ebremer/lws-fuse) does.
