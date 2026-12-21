---
title: Reference
nav_order: 6
description: Every option, variable, file, limit and error code of lws-fuse.
---

# Reference

```
lws-fuse mount [OPTIONS] <URL> [MOUNT_POINT]
lws-fuse --version
lws-fuse help
```

`lws-fuse mount --help` has the same options, in the version that you have.

## Arguments

| Argument | What it is |
|---|---|
| `<URL>` | The address of the storage's description, or of a container in it. `https` or `http`, without a user name or password |
| `[MOUNT_POINT]` | Where to mount it. On Windows a free drive letter, or a directory that does not exist yet: `L:` if you do not say. On Linux an empty directory, which is created if it is missing: `/tmp/lws` if you do not say |

## Options

| Option | What it does |
|---|---|
| `--lose-access-rules` | Rename also what has access rules of its own which cannot be given to the copy. They are lost then: the rules of the directory apply, so that others may be able to read it. See [Renaming and moving](renaming.md#what-has-access-rules-of-its-own) |
| `-h`, `--help` | Show the options: `-h` in short, `--help` in full |

### Signing in

[Signing in](signing-in.md) explains them. One that does not go with the `--auth` that you have chosen is an error.

| Option | For `--auth` | What it does |
|---|---|---|
| `--auth HOW` | | `token`, `openid`, `did-key`, `cid` or `saml`. If you do not say, it is with an access token, or else not at all |
| `--token-file FILE` | `token`, or none | The file with the access token. Otherwise it is taken from `LWS_TOKEN` |
| `--issuer URL` | `openid` | The address of the provider. Required |
| `--client-id ID` | `openid` | What the provider calls this program. Required |
| `--client-secret-file FILE` | `openid` | A file with the client's secret, if it has one. Otherwise it is taken from `LWS_CLIENT_SECRET` |
| `--scope SCOPES` | `openid` | What to ask the provider for, in the place of `openid offline_access` |
| `--log-in-again` | `openid` | Log in again, also if an earlier login is still valid |
| `--no-browser` | `openid` | Show the address of the login page, but do not open it |
| `--refresh-token-file FILE` | `openid` | A file with a refresh token that you have got elsewhere, so that nobody has to log in. Otherwise it is taken from `LWS_REFRESH_TOKEN` |
| `--key-file FILE` | `did-key`, `cid` | The file with your key, which is created if it is missing. `did-key.jwk` or `cid.jwk` in `.lws` if you do not say |
| `--cid URL` | `cid` | Your identity, which is the URL of the document. Required |
| `--key-id ID` | `cid` | What the document calls your key, if that is not the identity with `#key-0` |
| `--saml-assertion FILE` | `saml` | The file with the assertion. Required. It is read whenever one is needed |
| `--auth-server URL` | all but `token` | Only sign in at this authorization server, and not wherever the storage says |

## Variables

| Variable | What it is for |
|---|---|
| `LWS_TOKEN` | An access token, if there is no `--token-file` |
| `LWS_CLIENT_SECRET` | The secret of the OpenID client, if there is no `--client-secret-file` |
| `LWS_REFRESH_TOKEN` | A refresh token, if there is no `--refresh-token-file` |
| `RUST_LOG` | How much to log: `error`, `warn`, `info` (as it is without this), `debug` or `trace`. Also for a part of the program: `lws_fuse_core=debug` |
| `HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY` | The proxy to use, and for what not to use it |
| `TMPDIR` on Linux, `TMP` on Windows | Where the directory for temporary files is |

## How it ends

| Status | What it means |
|---|---|
| 0 | It was unmounted. What could not be uploaded is in the [recovery directory](recovery.md), and the log says so |
| 1 | It could not be mounted, or a second Ctrl-C has ended it before everything was uploaded |
| 2 | The options are not right |

## Files

In the directory `.lws` in your home directory, which only you can read:

| File | What is in it |
|---|---|
| `did-key.jwk`, `cid.jwk` | [Your keys](signing-in.md#with-a-key-of-your-own). Keep them |
| `logins.json` | Logins at OpenID providers. Without it you have to log in again |
| `authorization-servers.json` | Which authorization servers have had [which ID tokens and assertions](signing-in.md#which-authorization-servers-get-an-id-token-or-assertion) |
| `*.lock` | Keep two mounts from writing the same file at once. They are empty |
| `recovery` | [Changes that could not be uploaded](recovery.md#what-is-in-the-recovery-directory) |

Elsewhere:

| Where | What it is |
|---|---|
| `lws-fuse-…` in the directory for temporary files | Local copies of the files that are being changed. Deleted at the end |
| `lws-fuse-names.json` in a folder of the storage | [The names that the server did not take](names.md#when-the-server-chooses-another-name) |

## Limits and times

None of these can be set.

| What | How long, how much or how often |
|---|---|
| Waiting for the server | 60 seconds for an answer to begin, and for each further piece of it. For a [patch](using-it.md#large-files) a second more for every 10 MB of the file |
| Trying a request again | Twice, after half a second and a second, or when the server says, if that is within 10 seconds. After a `429` or `503`, or a lost connection |
| Trying an upload again | After 30 seconds, then twice as long each time, up to 15 minutes |
| Trying a rename again, in the background on Windows | The same, up to 5 minutes |
| Holding back an empty file | 2 seconds |
| Noting names on the server | 2 seconds after the last change |
| Changes of others show after | 2 seconds or so |
| Reading ahead | 128 KiB, then twice as much each time, up to 4 MiB |
| Changing a file without downloading it | From 8 MiB on |
| Sending only what has changed | If that saves 64 KiB, and a quarter of the file |
| Renaming a directory | Up to 1000 files and directories in it |
| Uploading at once, when it is unmounted | 8 files |
| Logging in with a browser | 5 minutes |
| Length of a name | 255 bytes on Linux, 255 UTF-16 units on Windows |

On Linux a program passes its open files on to those that it starts, and each of them closes them. After three uploads in
this way, those that follow are spaced out, from 1 second to 1 minute. The last one to close the file uploads the rest.

## Errors

What a program gets, by what the server has answered:

| The server says | On Linux | On Windows |
|---|---|---|
| `404`, `410` | `ENOENT` | `ERROR_FILE_NOT_FOUND` |
| `401`, `403`, `405`, or no sign-in | `EACCES` | `ERROR_ACCESS_DENIED` |
| `412`: it has another version | `ESTALE` | `ERROR_FILE_INVALID` |
| `400`, `415` | `EINVAL` | `ERROR_INVALID_PARAMETER` |
| `413` | `EFBIG` | `ERROR_FILE_TOO_LARGE` |
| `507`, or this computer has no room | `ENOSPC` | `ERROR_DISK_FULL` |
| `429`, `503`, also after trying again | `EAGAIN` | `ERROR_BUSY` |
| `501` | `ENOSYS` | `ERROR_NOT_SUPPORTED` |
| `409`, any other error, or nothing | `EIO` | `ERROR_IO_DEVICE` |

## Media types

A new file is given a media type by the ending of its name, such as `text/turtle` for `.ttl`, `image/jpeg` for `.jpg` and
`text/markdown` for `.md`. If lws-fuse does not know the ending, it is `application/octet-stream`. A file that exists keeps
the type that the server has for it.
