---
title: Renaming and moving
parent: Using a mounted storage
nav_order: 2
description: Why renaming copies, what goes with it to the new name, and what happens to access rules.
---

# Renaming and moving

LWS has no way to rename something. To copy it and delete the original is what is left. That takes time for large files.
The original is only deleted when the copy is complete, and if it is still the version that was copied.

To move something to **another directory under the same name** is different. If the server offers that, it does it in one
step, however much is in it, and nothing is lost. Otherwise it is a copy, too.

## Directories

A directory is copied with everything in it, if that is not more than 1000 files and directories. With more:

- On Linux, `mv` copies them one by one itself, without their links and descriptions, and only the first 1000 are checked
  for [access rules](#what-has-access-rules-of-its-own).
- On Windows the rename fails, as if to another drive. Create the new directory, and move the files there.

If something in it cannot be copied, what was copied is deleted again, and everything is as it was.

## What goes with it

**The links** that a file or directory has on the server (in its linkset), to a licence or an author for example, go with
it to the new name:

- Links to something that is renamed with it lead to where that is then.
- A file that is replaced keeps its links, and gets those of the one that takes its place.
- If the server does not take some, they are saved in the [recovery directory](recovery.md), and lws-fuse says so.

**The description,** which is RDF that the server keeps beside it, such as a title or keywords, goes with it, too. The
same holds for that. What it says about the old URL is about the new one then, and everything else stays as it is.

**The content** of a file is never changed, even if it is RDF that mentions the old URL.

Programs that copy a file themselves, such as `cp` and the Explorer, only copy what is in it, and not its links, its
description or its access rules.

### Editors that keep a backup

Some editors, such as vim and Emacs, rename the old file to a backup when they save, and write a new one. lws-fuse
notices that, and gives the new file the links and the description, too: before the backup is deleted, if that is done
within ten seconds, or at once, if it is called like a backup (`notes.txt~`, `notes.txt.~1~`). If the server cannot take
them at the moment, the backup cannot be deleted either, as they would be lost.

There is one place on Windows where this does not help: the top folder of a storage that is mounted into a folder, and
not at a drive letter. The vim, `mv` and other programs that come with Git for Windows, and those of Cygwin, think that a
new name there is on another drive. So they copy the file and delete the original, and its links, its description and its
access rules are lost. Use a drive letter with them.

## What has access rules of its own

On some servers, those with [Web Access Control](https://solidproject.org/TR/wac), a single file or directory can have
rules of its own: only you may read it, say. A plain copy would not have them. The rules of the directory that it is in
would apply, and others might be able to read it. So **the copy is given the rules of the original** before anything is
in it, with what they say about the original said about the copy. Only then does it get its content, and the original is
deleted.

- That needs a server that takes them as they were sent, which lws-fuse reads back to see, and you have to be allowed to
  change who has access (`acl:Control`). Rules of another kind, such as Access Control Policies, are not copied, as
  lws-fuse cannot know what they mean.
- Where they cannot be copied, **lws-fuse does not rename what has rules of its own,** nor a directory with such a thing
  in it. The program is told that it is not allowed to, and the log says why.
- To rename it all the same, mount with `--lose-access-rules`, and give it its rules again afterwards.
- If you may not see the rules of something, lws-fuse cannot know whether it has any of its own. It is renamed then, and
  the log says so once.
- What the server moves to another directory in one step keeps its rules.

### When a program saves such a file

- A file that is replaced keeps its rules, unless the one that replaces it has some of its own. So editors can save it,
  even those that write a new file first and then give it the name of the old one. Only until then that new file has the
  rules of the directory.
- Some programs copy what they are not allowed to rename, and delete the original. If there is something at the new name
  by then, lws-fuse refuses that, too, but only once: if you delete it again, it is gone. So vim can save such a file,
  which keeps its rules. The copy that it makes has those of the directory, as long as it is there.
- Where the rules cannot be copied, a program that insists on renaming the old file to a backup cannot save it. It gets
  an error, and the file stays as it was.

## While it takes long

**On Windows** nothing else is done on a drive while something on it is renamed. So if that takes longer than a second,
it goes on in the background, and looks as if it were done:

- The new name is there at once, with everything in it. You can go on working with it. What you change is uploaded when
  the copy is complete.
- Only to create directories in it, to delete or rename something in it, or to use the old name again, has to wait. So
  does everything else on the drive then.
- If the server cannot be reached meanwhile, it is tried again. If it refuses something, the old name is there again, and
  lws-fuse says why: no program can be told any more.
- Unmounting waits for it. If lws-fuse is killed or stopped before that, the original is still there, and a part of the
  copy may be, too.

**On Linux** a program waits until its rename is done. Meanwhile only new files in the same directory have to wait.
