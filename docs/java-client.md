---
title: Coming from the Java client
nav_order: 10
description: What the options of the Java client are called here, and what is different.
---

# Coming from the Java client

lws-fuse is the Rust counterpart of the [Java client](https://github.com/ebremer/lws-fuse) of the same name. It does the
same, without Java, and with options instead of properties.

## What is different

- **Servers of older drafts** are not supported. lws-fuse follows the drafts of 18 December 2026. If you need others, keep
  the Java client for them.
- **No secret is given on the command line,** as other users of the computer can read it there. Put it into a file, or a
  variable.
- **Your keys can go on as they are.** `did-key.jwk` and `cid.jwk` in `.lws` are read by both, so you stay who you are.
- **Logins are not taken over** from the Java client's `credentials.properties`, so you log in once more. Many providers
  accept a refresh token only once, and the two clients would take it from each other.
- **The driver on Linux** is FUSE 3, and not libfuse 2.
- **macOS** is not supported here.

## Options

| Java | Here |
|---|---|
| `-Dlws.base`, `-Dlws.mount` | the two arguments of `lws-fuse mount` |
| `-Dlws.token` | not possible; use a file or `LWS_TOKEN` |
| `-Dlws.tokenFile` | `--token-file` |
| `-Dlws.login=true` | `--auth openid` |
| `-Dlws.issuer`, `-Dlws.clientId` | `--issuer`, `--client-id` |
| `-Dlws.clientSecret` | not possible; use a file or `LWS_CLIENT_SECRET` |
| `-Dlws.clientSecretFile` | `--client-secret-file` |
| `-Dlws.scope` | `--scope` |
| `-Dlws.forceLogin=true` | `--log-in-again` |
| `-Dlws.grant=refresh_token` | `--auth openid` with a refresh token, as follows |
| `-Dlws.refreshToken` | not possible; use a file or `LWS_REFRESH_TOKEN` |
| `-Dlws.refreshTokenFile` | `--refresh-token-file` |
| `-Dlws.auth=did-key`, `cid`, `saml` | `--auth did-key`, `cid`, `saml` |
| `-Dlws.keyFile` | `--key-file` |
| `-Dlws.cid`, `-Dlws.kid` | `--cid`, `--key-id` |
| `-Dlws.samlAssertion` | `--saml-assertion` |
| `-Dlws.authServer` | `--auth-server` |
| `-Dlws.tokenEndpoint` | none: the provider's configuration always says where that is |
| `-Dlws.grant=client_credentials`, `-Dlws.dpop`, `-Dlws.audience` | none: they are for servers of older drafts |

[Signing in](signing-in.md) says more about them, and the [reference](reference.md) has them all.
