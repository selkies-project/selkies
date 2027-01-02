---
title: Code signing policy
description: Who may sign the release files of Selkies, with whose certificate, and what the program sends where.
---

Free code signing provided by [SignPath.io](https://about.signpath.io), certificate by [SignPath Foundation](https://signpath.org)

Releases use the SignPath Foundation for code signing, on every platform whose format SignPath signs. It has accepted the project, and signing is being set up. **No file is signed yet**; a release says which of its files are. Until then, [check where a file comes from](windows.md#by-hand) with `gh attestation verify`.

The files are built from the tagged source by the project's public [release workflow](https://github.com/selkies-project/selkies/blob/main/.github/workflows/release.yaml). Each release is then approved for signing by hand.

## Roles

- Committers and reviewers: the [members of the organization](https://github.com/orgs/selkies-project/people). One of them reviews every change from anybody else before it is merged.
- Approvers: the [owners of the organization](https://github.com/orgs/selkies-project/people?query=role%3Aowner).

GitHub requires a second factor of every member.

## Privacy

Selkies has no telemetry, and its server does not look for updates. The [native client](client.md#a-newer-version) asks GitHub for the number of the newest release, at most once a day, only after you turned that on. The request names neither you, your version, nor your system; GitHub sees the address it comes from ([GitHub's policy](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement)). Selkies streams your desktop, its sound, and what you type only to the browsers and native clients that sign in to your own server, and sends nothing to the project.

In the WebRTC mode, which is not the default, your server asks a public STUN server of Google, and the browser those of Google and Cloudflare, under which network address they are seen. These learn that address and nothing else from Selkies ([Google's policy](https://policies.google.com/privacy), [Cloudflare's policy](https://www.cloudflare.com/privacypolicy/)). Until you set a TURN server, both also use the public one of [Open Relay](https://www.metered.ca/tools/openrelay), which learns the address too, and passes the stream on, encrypted between your server and the browser, where the two find no direct path. The container images run a TURN server of their own instead, and ask a name server of Google for their public address when that mode starts. A STUN or TURN server that the settings name is asked before the public ones. Only a [configuration file](firewall.md) or a service for TURN credentials that names every server leaves the public ones out.

While a page that controls the session shows what a media player there plays, your server fetches the track's picture from the web address the player names, usually the music or video service's own, which so learns your server's address. [`SELKIES_MEDIA_ARTWORK="false|locked"`](settings.md) turns that off for every page.

Every other service, such as a webhook or another machine over VNC, is contacted only where you set it up.

What Selkies changes on a computer, and how to remove it, is in the [Windows guide](windows.md#what-it-changes-on-the-computer).
