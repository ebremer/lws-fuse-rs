---
title: Names
parent: Using a mounted storage
nav_order: 1
description: What lws-fuse does where the server gives files other names, and which names are possible.
---

# Names

In LWS it is the server that chooses the URL of a new file, and so its name. Programs look for a file under the name that
they gave it. So that is the name that lws-fuse shows, whatever the server calls it.

## When the server chooses another name

LWS only says how to create a file in a folder (`POST`), and then the server chooses the name. But a server may also
create a file just where it is asked to (`PUT`). lws-fuse tries that first, and the file has the name you gave.
`lws-server` does it, for one.

**If the server chooses another name,** you see the one that you gave all the same, and so do your programs. Many
servers replace spaces and all but the simplest characters, or the dot at the beginning: `My notes.txt` can become
`My-notes.txt` there, and `.git` `r-git`.

So that it is the same after the next mount, and on other computers, lws-fuse notes these names on the server, in a file
of that folder: **`lws-fuse-names.json`**. It does not show that file, but other programs that use the storage do, with
the names of the server. Where the server has kept all names, there is no such file.

- It is written two seconds later, so that the names of files that programs only need for a moment are never noted. If
  lws-fuse is killed before, the server's name is shown after the next mount.
- It only counts if the links of the folder lead to it, which only those may change who may change the folder. Otherwise
  anyone who may add files to it could make the files of others look like something else. If you may not, the names hold
  as long as the storage is mounted, and lws-fuse says so.
- Anyone who may read the folder can read the names in it, also of files that they may not see.
- If you delete it, the files have the names that the server chose, and nothing else is lost.

If two computers create a file of the same name at the same time, the server gives them two. The first to note its name
has it, and lws-fuse says what the other is called.

## Two of the same name

Two things in a folder can have the same name, where the server's URLs do not follow the folders, or where it has a file
and a folder of the same name. Then one has the name, where URLs that follow the folders would have it, and the others
have a number: `notes (2).txt`. Each keeps its number as long as nothing of that name comes or goes.

## Which names are possible

- **Upper and lower case are different,** on Windows too. `Notes.txt` and `notes.txt` are two files.
- **Windows does not allow** `: * ? " < > | \` in names, nor a space or a dot at the end. They are shown as similar
  looking characters of a private range, as with other programs that use WinFsp, and are the right ones on the server.
- **Names that end in `.acl`, `.acr`, `.meta` or `.desc`** are only ever suggested to the server. Servers keep access
  rules and other things about a file under such names, and a file there could change who has access.
- **A name that is too long** for the system, which is one of more than 255 characters, or bytes on Linux, is left out of
  the list.
