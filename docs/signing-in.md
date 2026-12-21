---
title: Signing in
nav_order: 3
description: The ways to tell a storage who you are, from an access token to a key of your own, and where your secrets are.
---

# Signing in

Many storages want to know who you are. `--auth` says how to tell them:

| `--auth` | You have | You also give |
|---|---|---|
| *(nothing)* | an access token, or nothing for what everybody may read | `--token-file`, or the variable `LWS_TOKEN` |
| `token` | an access token; it is an error if there is none | the same |
| `openid` | an account at an OpenID provider | `--issuer` and `--client-id` |
| `did-key` | a key of your own, which is also your identity | nothing |
| `cid` | a key of your own, which a document on the web names | `--cid` |
| `saml` | a SAML assertion from your identity provider | `--saml-assertion` |

The [reference](reference.md#signing-in) has every option, and so has `lws-fuse mount --help`. An option that does not go
with the way you have chosen is an error, rather than being ignored.

With all but a token, you sign in at an *authorization server* which the storage names, as the
[LWS OAuth Profile](https://w3c.github.io/lws-protocol/lws10-oauth/) describes it. There your credential is exchanged for
an access token, and that is all that the storage gets. `--auth-server URL` has lws-fuse sign in there only, wherever the
storage sends it. Authorization servers and providers have to be `https` addresses, or be on this computer.

If you do not know which one to take, ask whoever runs the storage: it depends on what its authorization server accepts.

## With an access token

```
lws-fuse mount https://storage.example/alice/ --token-file token.txt
```

This is for a token that you have got elsewhere. Without `--token-file`, it is taken from the variable `LWS_TOKEN`. It is
sent to this storage only. lws-fuse cannot get a new one when it is over: it says that the server does not accept it any
more, and you have to mount the storage again with another.

## With an OpenID account

This is LWS's [OpenID Connect suite](https://w3c.github.io/lws-protocol/lws10-authn-openid/).

```
lws-fuse mount https://storage.example/alice/ --auth openid \
    --issuer https://op.example --client-id https://app.example/client.json
```

Your browser opens the provider's own page, so lws-fuse never sees your password. The address is shown as
well, in case no browser opens; `--no-browser` only shows it. The browser has to run on the same computer,
because the provider sends it back to `http://127.0.0.1:<port>/callback`, on a port that is free. The
provider has to accept that address for this client. After 5 minutes without a login, lws-fuse gives up.

The login is saved in `.lws/logins.json` in your home directory, and the next mount goes on with it. When it
is over, you are asked to log in again; `--log-in-again` does that at once, to be somebody else for example.
Several mounts can use the same login at the same time.

- `--scope` replaces `openid offline_access`. Without `openid` there is nothing to sign in with. The other
  asks for a login that lasts, which some providers do not allow everybody: then `--scope openid` may do,
  and the login lasts as long as the provider likes.
- `--client-secret-file`, or the variable `LWS_CLIENT_SECRET`, is for a client that has a secret.
- `--refresh-token-file`, or `LWS_REFRESH_TOKEN`, goes on with a login that was made elsewhere. If the
  provider replaces that token, which many do each time, the file is of no use afterwards.

The storage's authorization server has to accept ID tokens that were issued to this client. For `lws-server`
that means that its setting `lws.audience` names the client id. Otherwise it answers that the `subject_token`
is not valid.

LWS wants the client id and the user's name in the ID token (`sub`) to be URIs, and the client id to be among
those that the token is for. lws-fuse says so if they are not, but tries anyway.

## With a key of your own

```
lws-fuse mount https://storage.example/alice/ --auth did-key
```

The first time, a key is created, in `.lws/did-key.jwk` in your home directory. lws-fuse says who you are with
it: `You are did:key:zDn…`. That is what the owner of the storage has to give access to.

**The key is your identity.** Whoever has the file can be you, and without it you are somebody else. So
lws-fuse never overwrites a key file: if it cannot be used, that is an error.

### With an identity on the web

```
lws-fuse mount https://storage.example/alice/ --auth cid --cid https://id.example/me
```

Your identity is a URL then, where a
[*controlled identifier document*](https://w3c.github.io/lws-protocol/lws10-authn-ssi-cid/) names your key. The key is in
`.lws/cid.jwk` in your home directory. Publish its public part in the document, which is all but the member `d`. The
document has to call it `https://id.example/me#key-0`, or what `--key-id` says.

### The key file

`--key-file` is for a key in another place. It is a private key as a JSON Web Key: one for P-256, as lws-fuse creates
it, or for Ed25519. The files of the [Java client](java-client.md) can be used as they are.

## With a SAML assertion

```
lws-fuse mount https://storage.example/alice/ --auth saml --saml-assertion assertion.xml
```

This is LWS's [SAML suite](https://w3c.github.io/lws-protocol/lws10-authn-saml/). The file is read whenever an access token
is needed. Assertions do not last long, so put a new one there before that.

## Which authorization servers get an ID token or assertion

An ID token or a SAML assertion is not made for one authorization server. Any that gets one could sign in
with it as you, wherever it is taken, and a storage can name any authorization server. So lws-fuse gives
them to the first authorization server that a storage names, and to no other unless you name it with
`--auth-server`. Once it has had them, it gets them from all mounts. Which servers have had which ID tokens
and assertions is noted in `.lws/authorization-servers.json` in your home directory: the ID tokens of a
provider for a client id, and the assertions that are put into one file. To take a server back, delete it
there. A key of your own is not affected, as what is signed with it is only good for one server.

## Where your secrets are

- No option takes a secret itself, since other users of the computer can read command lines.
- Keys, logins and what could not be uploaded are in files that only you can read, besides the system and its
  administrators.
- An access token is only sent to the storage that it is for.
- An ID token or SAML assertion only goes to the authorization servers that have had it already, or that you
  name (see [above](#which-authorization-servers-get-an-id-token-or-assertion)).
- None of them is ever logged.

## If it does not work

If you cannot be signed in, the storage is not mounted, and lws-fuse says why. If that happens later, programs
see "permission denied", and the reason is logged once.

[When something does not work](troubleshooting.md#signing-in) has what the messages mean.
