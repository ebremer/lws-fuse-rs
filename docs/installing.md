---
title: Installing
nav_order: 2
description: The filesystem driver that lws-fuse needs on Windows and Linux, and how to get lws-fuse itself.
---

# Installing

lws-fuse is one program without anything to install. It needs a filesystem driver, which lets a program provide a drive.
It runs on 64-bit PCs (x86-64) with Windows or Linux.

## The filesystem driver

**Windows:** [WinFsp](https://winfsp.dev/rel/) 2.1 or later. Take the installer from there, or run

```
winget install WinFsp.WinFsp
```

**Linux:** FUSE 3, for the program `fusermount3`. Many distributions have it already:

| Distribution | Command |
|---|---|
| Debian, Ubuntu | `sudo apt install fuse3` |
| Fedora | `sudo dnf install fuse3` |
| Arch | `sudo pacman -S fuse3` |

You need no administrator's rights to mount a storage after that.

## lws-fuse

Take it from the [releases](https://github.com/ebremer/lws-fuse-rs/releases), or [build it yourself](building.md). Each
release has an archive for Windows, one for Linux, which runs on every distribution, and a package for Debian and Ubuntu.

### The package for Debian and Ubuntu

Download `lws-fuse_0.1.0_amd64.deb`, and install it in the directory where it is:

```
sudo apt install ./lws-fuse_0.1.0_amd64.deb
```

That installs `fuse3` and `ca-certificates` as well, if they are missing. The documentation and the licences are in `/usr/share/doc/lws-fuse` then.
There are no updates by `apt upgrade`: for a new version, install its package in the same way.

### An archive

Each file has another with its checksum, to see whether it has arrived as it was made. On Linux:

```
sha256sum -c lws-fuse-0.1.0-x86_64-linux.tar.gz.sha256
```

In PowerShell, compare what this says with what is in the `.sha256` file:

```
Get-FileHash lws-fuse-0.1.0-x86_64-windows.zip
```

Unpack it, and put `lws-fuse`, or `lws-fuse.exe`, wherever your shell finds programs. The archive also has this
documentation, and the licences of everything that is in the program.

The program is not signed. So Windows may warn you of an unknown publisher when you first start it.

## See whether it works

```
lws-fuse --version
lws-fuse mount https://storage.example/alice/
```

If you have no storage at hand, there is a [small server to try it with](building.md#a-server-to-try-it-with) in the
source.

What lws-fuse has to say, it writes to the terminal. When the storage is there, that is, after the time:

```
INFO lws_fuse: Mounted https://storage.example/alice/ at /tmp/lws; press Ctrl-C to unmount
```

It keeps running as long as the storage is mounted, so go on in another terminal. If you see something else, look at
[When something does not work](troubleshooting.md).

## Removing it

Delete the program, or run `sudo apt remove lws-fuse` if you have installed the package. What it keeps is in the directory `.lws` in your home directory. Before you delete that, look at
two things in it:

- `recovery` has [changes that could not be uploaded](recovery.md).
- `did-key.jwk` and `cid.jwk` are [keys](signing-in.md#with-a-key-of-your-own). Without the key you are somebody else, and
  have no access to what was given to it.
