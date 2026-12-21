---
title: When something cannot be saved
parent: Using a mounted storage
nav_order: 3
description: Where your changes are if the server could not be reached, refused them, or had a newer version.
---

# When something cannot be saved

Your changes are not lost. They are in the directory `.lws/recovery` in your home directory, until the server has them.
What happens then depends on why it could not be done.

## The server cannot be reached, or fails

The mount keeps your version, and you go on seeing it. It tries again after 30 seconds, then less often, up to every
15 minutes, and whenever you save the file again. A copy is saved in the recovery directory meanwhile, and deleted once
the upload has succeeded. The log says so:

```
ERROR Cannot upload /docs/draft.txt: … Connection refused … The changes are kept, and saved as
      /home/alice/.lws/recovery/20261221T211739Z-docs_draft.txt
INFO  /docs/draft.txt has been uploaded after all
```

You need not do anything.

## The server refuses it

You have no right to change it, or it is too large, or the storage is full. Your version is kept and saved in the same
way, but lws-fuse does not try again by itself. Once the reason is gone, save the file again, or open and close it after
half a minute. Unmounting tries it once more, and so does the next mount.

## Somebody else has changed the file

If that has happened since you opened it, the server's version stays, and yours is only in the recovery directory. It is
not uploaded any more. Compare the two, and save what you want to keep.

Whether somebody else has changed a file, the server tells by its `ETag`, which LWS wants of it. Where it has only weak
ones, or none, lws-fuse goes by the date of the version instead. That has whole seconds: a change by somebody else in the
same second as the version that you began with is not noticed. Without a date either, the last one to save wins.

## When lws-fuse is killed

Nothing is lost then either. The next time you mount anything, it finds what was left:

- **What a program had finished** is uploaded the next time you mount the same URL, if the server still has the version
  that you had changed. Otherwise it stays in the recovery directory. The same goes for what could not be uploaded before
  you unmounted.
- **What a program was still writing** is put in the recovery directory, as it may make no sense.
- **If the computer itself went down,** all of it is put there, as not everything may have been on the disk. Look at it
  before you use it.

If something is left of another storage, lws-fuse says which one to mount for it.

On Linux the mount point says "Transport endpoint is not connected" after lws-fuse was killed, until you run
`fusermount3 -u` on it.

## What is in the recovery directory

The name of a copy tells when it was saved (in UTC) and the path of the file, with `_` for `/`:

```
20261221T211739Z-docs_draft.txt
```

| Name | What it is |
|---|---|
| `20261221T211739Z-docs_draft.txt` | your version of `/docs/draft.txt` |
| `….partial` | your changes to a [large file](using-it.md#large-files) and what was read of it, each in its place, with zeros for the rest. It is not the whole file |
| `….linkset.json`, `….description.ttl` | links, or a description, that the server did not take for a [new name](renaming.md#what-goes-with-it) |
| `….part` | a copy that was not completed |
| `.unsent` | a directory with notes on what is still to be uploaded. Leave it alone |

To have a file from there **not** uploaded, delete it before you mount the storage again. Copies of conflicts, links and
descriptions stay until you delete them.

## Whether a program notices

**On Linux** a program learns that saving has failed when it closes the file, though not every program looks: a shell does
not for `echo … > file`.

**Windows** has no way to tell it that, nor that a file could not be deleted. So look at what lws-fuse says if you are in
doubt. A program that flushes the file does learn of it.
