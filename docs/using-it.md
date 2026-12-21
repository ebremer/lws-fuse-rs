# Using a mounted storage

```
lws-fuse mount <URL> [MOUNT_POINT] [how to sign in]
```

The URL is that of a storage's description, or of any container in it, which is then all that you see. Use it as
the server writes it. Only a `/` that is missing at the end is tried as well.

The mount point is `L:` on Windows and `/tmp/lws` on Linux if you do not say. On Windows it can be a free drive
letter, or a directory that does not exist yet; on Linux an empty directory, or one that does not exist yet.
[Signing in](signing-in.md) explains the rest.

Only you can use the mounted storage, besides the system and its administrators. Others on the computer would
otherwise act in your name.

## What happens on the server

| You | The server is asked to |
|---|---|
| list a directory | list the container, page by page |
| open and read a file | send the parts that are read, and more and more ahead while you go on |
| save a file | replace it as a whole, when the program closes it, or only what has changed, if the server can do that |
| create a file or a directory | create it under this name; if the server does not do that, in the container, and please use this name. If it chooses another, that is noted, too |
| delete it | delete it; a directory only if it is empty |
| move it to another directory | change where it is, if the server offers that; otherwise as for a new name |
| give it a new name | store a copy under that name, and delete the original |

A change is on the server when the program has closed the file. A program that wants to be sure can flush it (`fsync`,
`FlushFileBuffers`). An empty file is held back for 2 seconds, since most programs create a file and only then write
to it.

## Large files

Changes are made in a local copy, in the directory for temporary files. What is sent to the server when the file is closed
depends on the server, and on the program:

- **Only what has changed,** if the server takes patches in the format VCDIFF (RFC 3284). No specification says that an
  LWS server has to, so lws-fuse looks for it: in the storage description, as Halcyon has it, and in what the server
  says that it accepts for a file (`Accept-Patch`). You need not do anything for that.
- **The whole file** otherwise, and always if that saves less than 64 KiB, or less than a quarter of the file. So it is
  if the program writes the file anew, as most editors and office programs do. Databases, disk images, logs, and
  programs that change the tags of pictures or music write only to the places that they change.

A patch names the version that it is for. If the server has something else, it refuses the patch, and nothing is changed
there. If it refuses it for another reason, the whole file is sent. With `RUST_LOG=debug` lws-fuse says which it was.

What is downloaded depends on that, too. If the server takes patches, a file of 8 MiB or more is not downloaded before the
first change. Only what a program reads of it is, and what is sent has no need of the rest. A smaller file is downloaded
as a whole, and so is any if the server does not take patches, unless the program clears it first.

That has a price. If somebody else changes such a large file at the same time, nobody can fetch the rest of your version
any more. Programs then get an error for what they have not read yet. The copy in `.lws/recovery` has your changes and
what was read, each in its place, and zeros for the rest. Its name ends with `.partial`, so that you do not mistake it for
the file.

## When something cannot be saved

Your changes are not lost:

- **The server cannot be reached, or fails.** The mount keeps your version, and you go on seeing it. It tries again
  after 30 seconds, then less often, and whenever you save the file again. A copy is saved in `.lws/recovery` in
  your home directory meanwhile, and deleted once the upload has succeeded.
- **The server refuses it,** as you have no right to change it, or it is too large, or the storage is full. The same,
  but it is not tried again by itself: save the file again, or open and close it after half a minute. Unmounting
  tries it once more, and so does the next mount.
- **Somebody else has changed the file since you opened it.** Then the server's version stays, and yours is only in
  `.lws/recovery`, with the time (in UTC) and the path in its name. Compare them, and save what you want to keep.

What is still not uploaded when you unmount, or when lws-fuse is killed, is uploaded the next time you mount the
same URL, if the server still has the version that you had changed. Otherwise it is in `.lws/recovery`. To have a
file from there not uploaded, delete it before you mount the storage again.

On Linux a program learns that saving has failed when it closes the file, though not every program looks: a shell
does not for `echo … > file`. Windows has no way to tell it that, nor that a file could not be deleted. So look at
what lws-fuse says if you are in doubt.

Whether somebody else has changed a file, the server tells by its `ETag`, which LWS wants of it. Where it has only weak
ones, or none, lws-fuse goes by the date of the version instead. That has whole seconds: a change by somebody else in the
same second as the version that you began with is not noticed. Without a date either, the last one to save wins.

If somebody else replaces a file while a program reads it, the program gets an error ("Stale file handle") for what it has
not read yet, rather than the beginning of one version and the end of another. Opened again, the file is the new one.

## Names

- **Some servers keep the name you give, others choose one.** LWS only says how to create a file in a folder (`POST`),
  and then the server chooses the name. But a server may also create a file just where it is asked to (`PUT`). lws-fuse
  tries that first. `lws-server` does it, for one.
- **If the server chooses another name,** you see the one that you gave all the same, and so do your programs. Many
  servers replace spaces and all but the simplest characters, or the dot at the beginning: `My notes.txt` can become
  `My-notes.txt` there, and `.git` `r-git`.
- So that it is the same after the next mount, and on other computers, lws-fuse notes these names on the server, in a
  file of that folder: `lws-fuse-names.json`. It does not show that file, but other programs that use the storage do,
  with the names of the server. Where the server has kept all names, there is no such file.
- That is done two seconds later, so that the names of files that programs only need for a moment are never noted. If
  lws-fuse is killed before, the server's name is shown after the next mount.
- The file only counts if the links of the folder lead to it, which only those may change who may change the folder.
  Otherwise anyone who may add files to it could make the files of others look like something else. If you may not,
  the names hold as long as the storage is mounted, and lws-fuse says so.
- If two computers create a file of the same name at the same time, the server gives them two. The first to note its
  name has it, and lws-fuse says what the other is called.
- Anyone who may read the folder can read the names in that file, also of files that they may not see.
- **Names that end in `.acl`, `.acr`, `.meta` or `.desc`** are only ever suggested. Servers keep access rules and
  other things about a file under such names, and a file there could change who has access.
- **Two things in a folder can have the same name,** where the server's URLs do not follow the folders, or where it
  has a file and a folder of the same name. Then one has the name, where URLs that follow the folders would have it,
  and the others have a number: `notes (2).txt`. Each keeps its number as long as nothing of that name comes or goes.
- **Upper and lower case are different,** on Windows too.
- **Windows does not allow** `: * ? " < > | \` in names, nor a space or a dot at the end. They are shown as similar
  looking characters of a private range, as with other programs that use WinFsp, and are the right ones on the server.
- A name that is too long for the system is left out of the list.

## Renaming and moving

To copy and delete is what LWS leaves for a new name. It takes time for large files. The original is only deleted when
the copy is complete, and if it is still the version that was copied.

A directory is copied with everything in it, if that is not more than 1000 files and directories. With more, `mv` on
Linux copies them one by one itself, without their links and descriptions, and only the first 1000 are checked for
access rules (see below). On Windows the rename fails: create the new directory, and move the files there.

The links that a file or directory has on the server (in its linkset), to a licence or an author for example, go with
it to the new name:

- Links to something that is renamed with it lead to where that is then.
- A file that is replaced keeps its links, and gets those of the one that takes its place.
- If the server does not take some, they are saved in `.lws/recovery`, and lws-fuse says so.

So does its description, which is RDF that the server keeps beside it, such as a title or keywords. The same holds for
that. What it says about the old URL is about the new one then, and everything else stays as it is. The content of a
file is never changed, even if it is RDF that mentions the old URL.

Programs that copy a file themselves, such as `cp` and the Explorer, only copy what is in it, and not its links, its
description or its access rules.

Some editors, such as vim and Emacs, rename the old file to a backup when they save, and write a new one. lws-fuse
notices that, and gives the new file the links and the description, too: before the backup is deleted, if that is done
within ten seconds, or at once, if it is called like a backup (`notes.txt~`, `notes.txt.~1~`). If the server cannot
take them at the moment, the backup cannot be deleted either, as they would be lost.

There is one place on Windows where this does not help: the top folder of a storage that is mounted into a folder, and
not at a drive letter. The vim, `mv` and other programs that come with Git for Windows, and those of Cygwin, think that
a new name there is on another drive. So they copy the file and delete the original, and its links, its description and
its access rules are lost. Use a drive letter with them.

A server that can move things to another directory does it in one step, however much is in it. Nothing is lost then.

On Windows nothing else is done on a drive while something on it is renamed. So if that takes longer than a second, it
goes on in the background, and looks as if it were done:

- The new name is there at once, with everything in it. You can go on working with it. What you change is uploaded when
  the copy is complete.
- Only to create directories in it, to delete or rename something in it, or to use the old name again, has to wait. So
  does everything else on the drive then.
- If the server cannot be reached meanwhile, it is tried again. If it refuses something, the old name is there again,
  and lws-fuse says why: no program can be told any more.
- Unmounting waits for it. If lws-fuse is killed or stopped before that, the original is still there, and a part of the
  copy may be, too.

On Linux a program waits until its rename is done. Meanwhile only new files in the same directory have to wait.

### What has access rules of its own

On some servers, those with Web Access Control, a single file or directory can have rules of its own: only you may read
it, say. A copy would not have them. The rules of the directory that it is in would apply, and others might be able to
read it. So **the copy is given the rules of the original** before anything is in it, with what they say about the
original said about the copy. Only then does it get its content, and the original is deleted.

- That needs a server that takes them as they were sent, which lws-fuse reads back to see, and you have to be allowed
  to change who has access (`acl:Control`). Rules of another kind, such as Access Control Policies, are not copied, as
  lws-fuse cannot know what they mean.
- Where they cannot be copied, **lws-fuse does not rename what has rules of its own,** nor a directory with such a thing
  in it. The program is told that it is not allowed to, and the log says why.
- To rename it all the same, mount with `--lose-access-rules`, and give it its rules again afterwards.
- If you may not see the rules of something, lws-fuse cannot know whether it has any of its own. It is renamed then, and
  the log says so once.
- A file that is replaced keeps its rules, unless the one that replaces it has some of its own. So editors can save it,
  even those that write a new file first and then give it the name of the old one. Only until then that new file has the
  rules of the directory.
- Some programs copy what they are not allowed to rename, and delete the original. If there is something at the new name
  by then, lws-fuse refuses that, too, but only once: if you delete it again, it is gone. So vim can save such a file,
  which keeps its rules. The copy that it makes has those of the directory, as long as it is there.
- Where the rules cannot be copied, a program that insists on renaming the old file to a backup cannot save it. It gets
  an error, and the file stays as it was.

## What there is not

- **Permissions and owners.** Everything belongs to you, and what you may do turns out when the server is asked.
  `chmod` and `chown` do nothing.
- **Symbolic and hard links, extended attributes, and locks** that other computers would notice.
- **Dates** that you set. The server has its own.
- **The free space.** A very large one is shown, as the server does not say.

Some servers store RDF, such as `.ttl` files, as data rather than as text. What you read back then says the same, but
is written differently, and something that is not valid is refused.

## How up to date it is

Your own changes show at once. Those of others take a few seconds. A file that a program has open and has changed
stays as it is for that program.

Dates are the server's, in whole seconds. Many servers change the date of a folder when something in it is created,
deleted or moved. When you have done that, lws-fuse asks for the new date the next time a program looks.

## Unmounting

Press Ctrl-C, or end the program (`SIGTERM`; on Linux `fusermount3 -u` does it, too). It first saves what is not
uploaded in `.lws/recovery`, then uploads it, and deletes the copies of what has arrived. A second Ctrl-C ends it
at once.

If it is killed, nothing is lost either. The next time you mount anything, it finds what was left:

- What a program had finished is uploaded, as after a failure (see above).
- What a program was still writing is put in `.lws/recovery`, as it may make no sense.
- If the computer itself went down, all of it is put there, as not everything may have been on the disk. Look at it
  before you use it.

On Linux the mount point then says "Transport endpoint is not connected" until you run `fusermount3 -u` on it.

## When something does not work

Run it with more to read: `RUST_LOG=debug lws-fuse mount …` (in PowerShell `$env:RUST_LOG = 'debug'` first).

| What you see | What it may be |
|---|---|
| "Permission denied" | You are not signed in, or have no right to do that. What lws-fuse says tells which |
| "I/O error" | The server cannot be reached, has failed, or has answered something that makes no sense |
| "File too large" | Larger than the server accepts |
| "No space left on device", "There is not enough space on the disk" | The storage is full, or this computer is: large files are first put in its directory for temporary files |
| "Stale file handle" | Somebody else has changed the file: while you changed it, and your version is in `.lws/recovery`, or while a program read it, which can open it again |
| "Function not implemented" | The server cannot do this |
| It says that the storage has no such root, or you may not see it | You are signed in as somebody who has no right to read it. If you have access to a container in it, mount that |
| It says that WinFsp is not installed | Install it from <https://winfsp.dev/> |
| It says that `fusermount3` is missing | Install the package `fuse3` |
| A sign-in that worked does not any more | The login may be over: mount the storage again, perhaps with `--log-in-again` |
