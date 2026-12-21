# lws-fuse

Mounts a [W3C Linked Web Storage](https://w3c.github.io/lws-protocol/lws10-core/) (LWS) as a local drive, so that
any program can use the files in it: Explorer, `ls`, an editor, `git`.

It is one program without anything else to install but a filesystem driver. It runs on Windows and Linux, and
follows the LWS drafts of 18 December 2026. This is the Rust counterpart of the
[Java client](https://github.com/ebremer/lws-fuse), without its support for servers of older drafts.

## Getting started

You need a filesystem driver:

- **Windows:** [WinFsp](https://winfsp.dev/) 2.1 or later.
- **Linux:** FUSE 3, which is the package `fuse3` of most distributions.

Then mount a storage, with its address:

```
lws-fuse mount https://storage.example/alice/
```

It is the drive `L:` on Windows then, and on Linux the directory `/tmp/lws`. To have it somewhere else, say where:

```
lws-fuse mount https://storage.example/alice/ S:
lws-fuse mount https://storage.example/alice/ ~/storage
```

Ctrl-C unmounts it, after everything has been uploaded.

Most storages want to know who you are:

```
lws-fuse mount https://storage.example/alice/ --auth openid --issuer https://op.example --client-id https://app.example/client.json
lws-fuse mount https://storage.example/alice/ --auth did-key
```

The first opens your browser to log in. The second uses a key of your own, which is created if you have none.
[Signing in](docs/signing-in.md) has the details, and the other ways.

## What to know

- **Files are uploaded when they are closed.** If the server takes VCDIFF patches, as Halcyon does, only what has
  changed in a large file is sent, and only what is read of it is downloaded. Otherwise one byte that has changed
  downloads all of it, and sends all of it.
- **Nothing is lost quietly.** If a file cannot be uploaded, or somebody else has changed it meanwhile, your version
  is saved in `.lws/recovery` in your home directory, and the log says so. What could not be uploaded before the end,
  even if lws-fuse was killed, is uploaded the next time.
- **Files keep the names you give them,** also on servers that call them something else. lws-fuse notes those names
  in a file of their folder, `lws-fuse-names.json`, which other programs that use the storage see.
- **A new name means a copy.** LWS cannot rename, so the file is copied and the original deleted. To another folder
  under the same name, the server can move it at once, if it offers that.
- **What has access rules of its own takes them along,** where they are those of Web Access Control: the copy gets
  them before anything is in it. Otherwise it [keeps its name](docs/renaming.md#what-has-access-rules-of-its-own),
  unless you want to lose them.
- **There are no permissions, links or locks.** What you may do is up to the server.

[Using it](docs/using-it.md) explains this and more, and there is a page for
[when something does not work](docs/troubleshooting.md). All of the documentation is in [`docs`](docs/index.md), and at
<https://ebremer.github.io/lws-fuse-rs/>.

## Building it

With Rust 1.87 or later, and on Windows with WinFsp installed together with its "Developer" feature:

```
cargo build --release
```

That makes `target/release/lws-fuse`. `cargo test` tries it against a server of its own, `lws-mock`, on real mounts.
`scripts/check.sh` does that and all other checks, on Windows also for Linux, in WSL. They run on your own computer
only, so run them before you push.
`scripts/release.sh` builds what a release consists of: one archive for Windows, in Git Bash, and one for Linux that
runs on every distribution. [Building it](docs/building.md) says more. [TODO.md](TODO.md) has the plan, the design, and
what was checked how.

## Licence

[MIT](LICENSE). On Windows it uses WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos,
<https://github.com/winfsp/winfsp>, under its exception for free software.
