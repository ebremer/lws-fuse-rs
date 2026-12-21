---
title: Building it
nav_order: 9
description: Building lws-fuse from its source, trying it without a storage, the tests, a release, and this documentation.
---

# Building it

You need

- [Rust](https://rustup.rs/) 1.87 or later;
- on Linux, a C compiler, such as `gcc`;
- on Windows, the C++ build tools of Visual Studio, and [WinFsp](https://winfsp.dev/rel/) installed together with its
  feature "Developer", which the installer does not choose by itself.

Then:

```
git clone https://github.com/ebremer/lws-fuse-rs.git
cd lws-fuse-rs
cargo build --release
```

That makes `target/release/lws-fuse`, or `lws-fuse.exe`. To run it, you need the
[filesystem driver](installing.md#the-filesystem-driver), too.

## A server to try it with

`lws-mock` is the server that the tests use. It keeps everything in memory, asks nobody who they are, and shows each request
that it gets. So it is also good for finding out what lws-fuse does:

```
cargo run -p lws-mock
```

It says where its storage is. Mount that in another terminal:

```
cargo run -p lws-fuse -- mount http://127.0.0.1:8765/storage
```

It listens on the port 8765, or on one that you give it, and can behave like different servers:

```
cargo run -p lws-mock -- 9000 put move
```

| Word | What the server does then |
|---|---|
| `put` | Creates what a `PUT` does not find, so that files keep their names |
| `move` | Lets clients move files and folders |
| `flat` | Has URLs that do not follow the folders |
| `paged` | Lists two members to a page |
| `links` | Lets clients add links of their own |
| `exposed` | Has more about each member in the listings |

## Tests and checks

```
cargo test --workspace
```

The tests of `lws-fuse` itself mount `lws-mock`, so they need the driver. All others do not.

`scripts/check.sh` does that and all other checks: the format, `clippy`, the oldest Rust that is supported, and with
[`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny) the licences and known faults of the dependencies. On Windows it
runs in Git Bash, and does all of it for Linux as well, in WSL. `scripts/check.sh --here` leaves that out.

There are no checks on GitHub, so run it before you push.

If you mend a fault, add a test that fails without that. To see whether it does, break the code again on purpose.

## A release

`scripts/release.sh` builds what a release has for the system that it runs on, and checksums, in `target/dist`:

- on Windows, in Git Bash, `lws-fuse-<version>-x86_64-windows.zip`, which needs no Visual C++ runtime;
- on Linux `lws-fuse-<version>-x86_64-linux.tar.gz`, which is linked statically, and so runs on every distribution. That needs
  `rustup target add x86_64-unknown-linux-musl` and `musl-gcc`, which is in the package `musl-tools` on Debian and Ubuntu;
- on Linux also `lws-fuse_<version>_amd64.deb`, the package for Debian and Ubuntu. `scripts/deb.sh` makes it of the archive,
  with `dpkg-deb`, so the same program is in both.

The licences of everything in the program are collected from the dependencies. If one has no licence file, the script says so,
and the text has to be added to `scripts/licenses`.

## This documentation

It is the directory [`docs`](https://github.com/ebremer/lws-fuse-rs/tree/main/docs), and also a site, which
[GitHub Pages](https://docs.github.com/pages) makes of it with Jekyll and the theme
[Just the Docs](https://just-the-docs.com/). The pages are in the archives of a release, too.

- Each page begins with its `title` and its place in the navigation, `nav_order`. A page below another one has a `parent`.
- Link to another page by its file, such as `names.md#two-of-the-same-name`. That works on the site, on GitHub and in the
  archives.
- Link to anything outside of `docs` with its whole address on GitHub. The site does not have it.

To see it before you push, with Docker:

```
docker run --rm -it -p 4000:4000 -v "$PWD/docs:/site" -w /site ruby:3.3 \
  sh -c "bundle install && bundle exec jekyll serve --host 0.0.0.0"
```

Then open <http://localhost:4000/>. With Ruby 3.3 on your computer, `bundle install` and `bundle exec jekyll serve` in `docs`
do the same.

The site is published when something is pushed to `main`. In the settings of the repository, under *Pages*, the source has to
be *Deploy from a branch*, with the branch `main` and the folder `/docs`.
