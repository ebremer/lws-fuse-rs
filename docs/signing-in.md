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

`lws-fuse mount --help` describes every option.

With all but a token, you sign in at an *authorization server* which the storage names. There your
credential is exchanged for an access token, and that is all that the storage gets. `--auth-server URL`
has lws-fuse sign in there only, wherever the storage sends it. Authorization servers and providers have to
be `https` addresses, or be on this computer.

### Which authorization servers get an ID token or assertion

An ID token or a SAML assertion is not made for one authorization server. Any that gets one could sign in
with it as you, wherever it is taken, and a storage can name any authorization server. So lws-fuse gives
them to the first authorization server that a storage names, and to no other unless you name it with
`--auth-server`. Once it has had them, it gets them from all mounts. Which servers have had which ID tokens
and assertions is noted in `.lws/authorization-servers.json` in your home directory: the ID tokens of a
provider for a client id, and the assertions that are put into one file. To take a server back, delete it
there. A key of your own is not affected, as what is signed with it is only good for one server.

## With an OpenID account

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

With `--auth cid --cid https://id.example/me`, your identity is a URL instead, where a *controlled identifier
document* names your key. The key is in `.lws/cid.jwk`; publish its public part, which is all but the member
`d`. The document has to call it `https://id.example/me#key-0`, or what `--key-id` says.

`--key-file` is for a key in another place. The files of the Java client can be used as they are.

## With a SAML assertion

```
lws-fuse mount https://storage.example/alice/ --auth saml --saml-assertion assertion.xml
```

The file is read whenever an access token is needed. Assertions do not last long, so put a new one there
before that.

## Where your secrets are

- No option takes a secret itself, since other users of the computer can read command lines.
- Keys, logins and what could not be uploaded are in files that only you can read, besides the system and its
  administrators.
- An access token is only sent to the storage that it is for.
- An ID token or SAML assertion only goes to the authorization servers that have had it already, or that you
  name (see above).
- None of them is ever logged.

If you cannot be signed in, the storage is not mounted, and lws-fuse says why. If that happens later, programs
see "permission denied", and the reason is logged once.

## Coming from the Java client

| Java | Here |
|---|---|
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
| `-Dlws.base`, `-Dlws.mount` | the two arguments of `lws-fuse mount` |
| `-Dlws.tokenEndpoint` | none: the provider's configuration always says where that is |
| `-Dlws.grant=client_credentials`, `-Dlws.dpop`, `-Dlws.audience` | none: they are for servers of older drafts, which lws-fuse does not support |

Logins are not taken over from the Java client's `credentials.properties`, so you log in once more. Many
providers accept a refresh token only once, and the two clients would take it from each other.
