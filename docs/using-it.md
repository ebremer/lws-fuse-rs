---
title: Using a mounted storage
nav_order: 4
has_children: true
description: Mounting and unmounting a storage, what happens on the server meanwhile, large files, and what there is not.
---

# Using a mounted storage

```
lws-fuse mount <URL> [MOUNT_POINT] [how to sign in]
```

The **URL** is that of a storage's description, or of any container in it, which is then all that you see. Use it as the
server writes it. Only a `/` that is missing at the end is tried as well.

The **mount point** is `L:` on Windows and `/tmp/lws` on Linux if you do not say. On Windows it can be a free drive
letter, or a directory that does not exist yet, in one that does. On Linux it is an empty directory, or one that does not
exist yet, which is then created, and removed again at the end.

[Signing in](signing-in.md) explains the rest, and the [reference](reference.md) lists every option.

Only you can use the mounted storage, besides the system and its administrators. Others on the computer would otherwise
act in your name.

You can mount several storages at once, each with an lws-fuse and a mount point of its own.

## What happens on the server

| You | The server is asked to |
|---|---|
| list a directory | list the container, page by page |
| open and read a file | send the parts that are read, and more and more ahead while you go on |
| save a file | replace it as a whole, when the program closes it, or only [what has changed](#large-files), if the server can do that |
| create a file or a directory | create it under this name; if the server does not do that, in the container, and please use this name. If it [chooses another](names.md), that is noted, too |
| delete it | delete it; a directory only if it is empty |
| move it to another directory | change where it is, if the server offers that; otherwise as for a new name |
| give it a new name | store a [copy](renaming.md) under that name, and delete the original |

A change is on the server when the program has closed the file. A program that wants to be sure can flush it (`fsync`,
`FlushFileBuffers`). An empty file is held back for 2 seconds, since most programs create a file and only then write to
it.

If that fails, your changes are [not lost](recovery.md).

## Large files

Changes are made in a local copy, in the directory for temporary files. What is sent to the server when the file is
closed depends on the server, and on the program:

- **Only what has changed,** if the server takes patches in the format VCDIFF
  ([RFC 3284](https://www.rfc-editor.org/rfc/rfc3284)). No specification says that an LWS server has to, so lws-fuse
  [looks for it](servers.md#patches-for-large-files). You need not do anything for that.
- **The whole file** otherwise, and always if a patch would save less than 64 KiB, or less than a quarter of the file.
  So it is if the program writes the file anew, as most editors and office programs do. Databases, disk images, logs, and
  programs that change the tags of pictures or music write only to the places that they change.

A patch names the version that it is for. If the server has something else, it refuses the patch, and nothing is changed
there. If it refuses it for another reason, the whole file is sent, and the log says so. With `RUST_LOG=debug` you also
see how much was sent when a patch has worked.

What is downloaded depends on that, too. If the server takes patches, a file of 8 MiB or more is not downloaded before
the first change. Only what a program reads of it is, and what is sent has no need of the rest. A smaller file is
downloaded as a whole, and so is any if the server does not take patches, unless the program clears it first.

That has a price. If somebody else changes such a large file at the same time, nobody can fetch the rest of your version
any more. Programs then get an error for what they have not read yet. The copy in the
[recovery directory](recovery.md#what-is-in-the-recovery-directory) has your changes and what was read, each in its
place, and zeros for the rest. Its name ends with `.partial`, so that you do not mistake it for the file.

## How up to date it is

Your own changes show at once. Those of others take a few seconds. A file that a program has open and has changed stays
as it is for that program.

If somebody else replaces a file while a program reads it, the program gets an error ("Stale file handle" on Linux) for
what it has not read yet, rather than the beginning of one version and the end of another. Opened again, the file is the
new one.

Dates are the server's, in whole seconds. Many servers change the date of a folder when something in it is created,
deleted or moved. When you have done that, lws-fuse asks for the new date the next time a program looks.

## What there is not

- **Permissions and owners.** Everything belongs to you, and what you may do turns out when the server is asked. `chmod`
  and `chown` do nothing.
- **Symbolic and hard links, extended attributes, and locks** that other computers would notice.
- **Dates** that you set. The server has its own. Programs that set them are not told that nothing has come of it, as
  many would take the whole copy for failed.
- **The free space.** A very large one is shown, as the server does not say.

Some servers store RDF, such as `.ttl` files, as data rather than as text. What you read back then says the same, but is
written differently, and something that is not valid is refused.

## Unmounting

Press Ctrl-C, or end the program (`SIGTERM`; on Linux `fusermount3 -u` on the mount point does it, too). It first saves
what is not uploaded in the recovery directory, then uploads it, and deletes the copies of what has arrived. A second
Ctrl-C ends it at once.

What happens if it is killed, or the computer goes down, is under
[When lws-fuse is killed](recovery.md#when-lws-fuse-is-killed).
