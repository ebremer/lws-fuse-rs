---
title: Servers
nav_order: 7
description: What lws-fuse makes of what an LWS server offers, which servers were tried, and what to know if you run one.
---

# Servers

lws-fuse follows the drafts of 18 December 2026: the
[LWS core protocol](https://w3c.github.io/lws-protocol/lws10-core/), the
[LWS OAuth Profile](https://w3c.github.io/lws-protocol/lws10-oauth/), and the three ways to sign in,
[OpenID Connect](https://w3c.github.io/lws-protocol/lws10-authn-openid/),
[controlled identifiers](https://w3c.github.io/lws-protocol/lws10-authn-ssi-cid/) and
[SAML](https://w3c.github.io/lws-protocol/lws10-authn-saml/). Any server that does so can be mounted. Some offer more than
they have to, and then lws-fuse can do more.

## What a server can offer

| If the server … | then lws-fuse … | and otherwise … |
|---|---|---|
| creates what a `PUT` with `If-None-Match: *` does not find | gives new files exactly the name they are to have | creates them with `POST`, and [notes the names](names.md#when-the-server-chooses-another-name) that the server changes |
| sends strong `ETag`s | never overwrites what somebody else has changed | goes by the date, which has [whole seconds](recovery.md#somebody-else-has-changed-the-file) |
| answers requests for a range | downloads only what a program reads | downloads the whole file, once |
| takes [patches](#patches-for-large-files) in the format VCDIFF | sends only what has changed in a large file | sends all of it |
| has the capability `MoveResource` | moves something to another directory in one step | copies it, and deletes the original |
| lets clients change a linkset, with a JSON Patch | keeps the [links](renaming.md#what-goes-with-it) of what is renamed | saves them on your computer |
| keeps a description beside each resource | keeps that, too, when something is renamed | has nothing to keep |
| has [Web Access Control](https://solidproject.org/TR/wac), and shows the rules with a link `rel="acl"` | gives a copy the [rules of the original](renaming.md#what-has-access-rules-of-its-own) | knows nothing of access rules |
| says the size and the date of each member in a listing | shows a directory with one request | asks for the size of each file |

lws-fuse finds all of this out by itself.

## Which were tried

On 19 and 20 December 2026, on Windows and Linux, with programs such as Explorer, PowerShell, VS Code, `git`, vim, `tar`
and `rsync`:

| | [`lws-server`](https://github.com/ebremer/lws-server) | [`lwsd`](https://github.com/linkedwebstorage/lwsd) 0.0.7 | [Halcyon](https://github.com/halcyon-project/Halcyon-java) |
|---|---|---|---|
| Names of new files | kept, but for those with a `%` | the server chooses, and allows no dot at the beginning | the server chooses in storages with opaque URLs |
| Only what has changed is sent | no | no | yes |
| Access rules go with a copy | yes, in its mode for Web Access Control | not tried | not tried |
| Signing in | with a key, and with an OpenID account at Keycloak 26.6 | not tried | not tried |

`lws-server` has the same author as lws-fuse. If you have tried another server, or something here does not hold any more,
[please say so](https://github.com/ebremer/lws-fuse-rs/issues).

## If you run a server

### Signing in

- **An OpenID account:** your authorization server has to accept ID tokens that were issued to the client that is given
  with `--client-id`. With `lws-server` that is its setting `lws.audience`. The provider has to let this client send
  users back to `http://127.0.0.1:<port>/callback`, on any port.
- **A key:** give access to the identity that lws-fuse shows, such as `did:key:zDn…`. The metadata of the authorization
  server should name `did:key` in `subject_identifier_types_supported`. lws-fuse warns the user if it does not.
- **A provider that names another authorization server than before** is a problem for those who sign in with ID tokens or
  SAML assertions. lws-fuse [does not give them](signing-in.md#which-authorization-servers-get-an-id-token-or-assertion)
  to the new one until the user says so.

### Patches for large files

LWS only names a format of patches for JSON. For other files, lws-fuse uses VCDIFF
([RFC 3284](https://www.rfc-editor.org/rfc/rfc3284)) with the media type `application/vcdiff`. It looks for that in two
places:

1. **The storage description,** for a capability of the type `https://halcyon.is/ns/PatchFormats`. Its
   `https://halcyon.is/ns/patchFormat` has to be, or contain, `application/vcdiff`. Its
   `https://halcyon.is/ns/maxPatchable` is how many bytes of the new file a window may make at most: 1 MiB if it is
   missing, and never more than 4 MiB.
2. **The answer to `OPTIONS`** for the file, whose `Accept-Patch` ([RFC 5789](https://www.rfc-editor.org/rfc/rfc5789)) has
   to name it. That is asked once for each media type.

A patch always comes with an `If-Match`, so the server needs strong `ETag`s. Each window has the checksum that `xdelta3`
gives it, unless lws-fuse does not have all of its bytes.

If a patch is refused with `400`, `405`, `415`, `422` or `501`, lws-fuse sends no more of them to this server until the
next mount. After most other errors it sends the whole file this once. It does not if that would fail as well: with `401`,
`429`, `503` or `507`, or with `412`, as somebody else has changed the file then.

### Being asked too much

lws-fuse waits as long as a `Retry-After` says after a `429` or `503`, if that is no longer than 10 seconds. It calls itself
`lws-fuse/` and its version in `User-Agent`. The [reference](reference.md#limits-and-times) has the other times.

### The file `lws-fuse-names.json`

That is where lws-fuse notes the names that the server did not take: a JSON document in the folder, with the media type
`application/x.lws-fuse.names+json`. The linkset of the folder leads to it with the relation `urn:lws-fuse:names`. It is
only there where the server has changed a name. A server that creates with `PUT` will hardly have any.
