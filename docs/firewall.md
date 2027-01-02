---
title: WebRTC and Firewall Issues
description: STUN and TURN configuration for the opt-in WebRTC transport on restrictive networks.
---

**This entire document applies only to the opt-in WebRTC transport (`--mode=webrtc`).** The default WebSocket transport streams over a single TCP port (default `8080`) and does not perform UDP hole-punching, so it needs no STUN/TURN server and is not affected by the firewall issues described here. WebTransport (`--mode=webtransport`) needs none either, only its one UDP port open to the page, by default the number of the web port. Reach for this page only after you have deliberately switched to WebRTC mode.

WebRTC uses the UDP protocol (and may use TCP in some cases when UDP is not available) to transport your desktop.

While WebRTC lets Selkies enjoy low latency and better performance in restrictive peer-to-peer scenarios, your network firewall may still prevent your WebRTC connection from establishing.

**(IMPORTANT) Instructions here are mandatory if the HTML5 web interface loads and the signaling connection says it works, but the WebRTC connection fails and therefore the remote desktop does not start.**

## The Easy Fix

This section is intended for starters and self-hosting users. You may require a [TURN Server](#turn-server) for more complex configurations.

### Self-Hosted Instances

For standalone self-hosted instances, **open one UDP port in your host server network and have every session use it**, as [below](#restricting-the-ports-port-range-udp-mux-tcp-mux-and-ice-lite): `--webrtc-udp-mux-port=59000`.

Without such a setting each session takes a UDP port from the range the system hands out, and that whole range has to be open: 32768–60999 on Linux, unless `/proc/sys/net/ipv4/ip_local_port_range` says otherwise, and 49152–65535 on Windows.

A configuration in your internet router called `Full Cone NAT` (otherwise called peer-to-peer/P2P mode or game mode) or (if not available) `(Address-)Restricted Cone NAT` is another alternative.

### Containers

For an easy fix for containers, add the option `--network=host` to your Docker® command, or add `hostNetwork: true` under your Kubernetes YAML configuration file's pod `spec:` entry, which should be indented in the same depth as `containers:` (note that your cluster may have not allowed this, resulting in an error).

**Note that running multiple desktop containers in one host under this configuration may be problematic and is not recommended. You must also pass new environment variables such as `-e DISPLAY=:22` and `-e SELKIES_PORT=8082` into the container, all not overlapping with any other X11 server or container in the same host. Selkies serves the web interface, signaling, and streaming on this single port; access the container using the specified `SELKIES_PORT`.**

This exposes your container to the host network, which disables container network isolation.

**The UDP ports in your host server network should still be open** or be under `Full Cone NAT`, as in [Self-Hosted Instances](#self-hosted-instances).

If this does not fix the connection issue (normally when the server is behind another additional firewall), you cannot use the above fixes for security or technical reasons, or when deploying multiple desktop containers in one host, **move on to the next section**.

### Static 1:1 NAT (cloud instance with a public IP)

If your host sits behind **static 1:1 NAT** — most commonly a cloud instance whose private address is mapped one-to-one to a fixed public/elastic IP, with the WebRTC UDP ports forwarded (see [Self-Hosted Instances](#self-hosted-instances)) — the host ICE candidates Selkies gathers still carry the *private* address, which a remote peer cannot reach, so the connection falls back to a TURN relay (or fails if none is configured). Set the command-line option `--webrtc-public-ip` or the environment variable `SELKIES_WEBRTC_PUBLIC_IP` to your public IPv4 and/or IPv6 address (comma- or space-separated to supply both); Selkies then advertises each address in its host ICE candidates of the matching family (equivalent to a `NAT1TO1` mapping) so the peer connects directly. Server-reflexive (STUN) and relay (TURN) candidates are left untouched, so hole-punching and TURN fallback still work if the direct path is blocked. Leave it empty (the default) on any host that is not behind static 1:1 NAT. An address that changes needs no setting where a STUN server answers, which is asked over IPv4 and IPv6 alike.

### Container Bridges

A Docker host carries a bridge for its containers (`docker0`, and a `br-…` bridge for each network created beside it), and the bridge's address is reached from the host's other networks only through the NAT Docker installs. A check the server sent from that address would leave with its source address and port rewritten, so the client would meet the server at an address and port it was never offered, outside a port range and past a mux port. Selkies therefore gathers no host candidate on Docker's bridges by default (`--webrtc-ignore-interfaces`, `SELKIES_WEBRTC_IGNORE_INTERFACES`: interface names, an entry ending in `*` naming every interface it begins). Another runtime's NAT bridge, such as libvirt's `virbr0`, is added to the list the same way. A container's own interface is not among them. Where a client reaches the server only through such a bridge (a Docker internal network), or the host's own network rides a bridge named `br-…`, set a list without it, or `none` to gather on every interface.

### Restricting the Ports: Port Range, UDP Mux, TCP Mux, and ICE-lite

Instead of the whole ephemeral UDP range above, the ports WebRTC uses on the host can be confined, the way Pion-based servers do it:

- **Port range** (`--webrtc-port-range=50000-50100`, `SELKIES_WEBRTC_PORT_RANGE`): every session's host ICE candidate binds a UDP port inside the window, tried in random order so concurrent sessions sharing one window spread without coordination. Open or forward exactly that range (`-p 50000-50100:50000-50100/udp`, without remapping). This is distinct from the TURN relay's `TURN_MIN_PORT`/`TURN_MAX_PORT`.
- **UDP mux** (`--webrtc-udp-mux-port=59000`, `SELKIES_WEBRTC_UDP_MUX_PORT`): every session shares one UDP port, bound once on each host address as the webrtc mode starts; sessions are told apart by their ICE username fragment, and STUN discovery rides the same port. Open or forward that single port (`-p 59000:59000/udp`). A port range set beside it is unused.
- **TCP mux / ICE-TCP** (`--webrtc-tcp-mux-port=59000`, `SELKIES_WEBRTC_TCP_MUX_PORT`): the server also accepts ICE-TCP connections on one TCP port and advertises it as a passive TCP host candidate beside the UDP ones, so a client on a network that blocks UDP still connects; the browser prefers UDP whenever it works. It may share its number with the UDP mux port (`-p 59000:59000/tcp`), and a port firewalls pass, such as 443, is the usual choice for public deployments. Media over TCP costs latency under loss, so keep UDP reachable where you can.
- **ICE-lite** (`--webrtc-ice-lite=true`, `SELKIES_WEBRTC_ICE_LITE`): the server's ICE agent offers host candidates only, takes the controlled role, and answers the browser's connectivity checks instead of running its own. Use it only where the host candidates are reachable as advertised: a public address, a static 1:1 NAT with `--webrtc-public-ip`, or forwarded mux ports. The server then uses no STUN or TURN of its own, though clients still receive them for candidates of their own, so a client behind a NAT keeps connecting through its reflexive or relayed address.

A container that exposes one port for both transports and advertises its public address:

```bash
docker run -p 8080:8080 -p 59000:59000/udp -p 59000:59000/tcp \
  -e SELKIES_MODE=webrtc -e SELKIES_WEBRTC_UDP_MUX_PORT=59000 -e SELKIES_WEBRTC_TCP_MUX_PORT=59000 \
  -e SELKIES_WEBRTC_PUBLIC_IP=203.0.113.5 -e SELKIES_WEBRTC_ICE_LITE=true ...
```

A port in use fails the webrtc mode as it starts rather than the first session, since a session that silently bound elsewhere would be unreachable through the forwarded port.

## TURN Server

A TURN server is required if trying to use this project inside a Docker® or Kubernetes container without host networking, or in other cases where the HTML5 web interface loads but the connection to the server fails.

**This is required for all WebRTC applications, especially since Selkies is self-hosted, unlike other proprietary services that provide a TURN server as part of the infrastructure.**

In most cases when either of your server or client does not have a restrictive firewall, the default Google STUN server configuration will work without additional configuration. However, when connecting from networks that cannot be traversed with STUN, a TURN server is required.

[Open Relay](https://www.metered.ca/tools/openrelay) is a free TURN server instance that may be used for personal testing purposes, but may not be optimal for production usage.

The [container images](components/desktop-image.md) bring a TURN server of their own, which starts with the WebRTC mode unless you set another. Publish its ports as shown there.

**While the [Open Relay](https://www.metered.ca/tools/openrelay) TURN server is the default outside the container images when no TURN server is set, because there is only one server location, any connection with the type `relay` will add substantial latency as well as stutters to your connections.**

For self-hosting with restricted host networks, [Cloudflare Calls TURN](https://developers.cloudflare.com/calls/turn/overview/) provides free geodistributed TURN servers for the first 1000 GB per month (0.05 USD per GB afterwards), using the `--enable-cloudflare-turn=`, `--cloudflare-turn-token-id=`, and `--cloudflare-turn-api-token=` options. Other cloud TURN server services also exist.

For higher data transfer quotas, using coTURN with the [Oracle Cloud Free Tier](https://www.oracle.com/cloud/free) Arm Compute Instance provides up to 10 TB Outbound Data Transfer every month, which accounts to a total of nearly 30 mbps bandwidth even when Selkies is utilized 24/7. You may also configure coTURN with any computer, server, cloud service, or virtual machine you want. Make sure to use a location that is as close as possible to the web client or the host server.

### Selkies with TURN Server Credentials

**Configure coTURN or any other TURN server by reading the later sections.**

After configuring your TURN server, the following options are required to be used with Selkies:

- TURN server hostname (command-line option `--turn-host=` or environment variable `SELKIES_TURN_HOST`, not used with `--rtc-config-json` JSON file authentication or `--turn-rest-uri` TURN REST API authentication)

- TURN server port (command-line option `--turn-port=` or environment variable `SELKIES_TURN_PORT`, not used with `--rtc-config-json` JSON file authentication or `--turn-rest-uri` TURN REST API authentication)

- You may set the command-line option `--turn-protocol=tcp` or the environment variable `SELKIES_TURN_PROTOCOL` to `tcp` if you are unable to open the UDP listening port to the internet for the coTURN container, or if the UDP protocol is blocked or throttled in your client network.

- You may also set the command-line option `--turn-tls=true` or the environment variable `SELKIES_TURN_TLS` to `true`, together with `--turn-protocol=tcp`, if TURN over TLS was properly configured with a certificate and key combination from a legitimate certificate authority such as [ZeroSSL](https://zerossl.com/features/acme/) or [Let's Encrypt](https://letsencrypt.org/getting-started/) with a valid hostname which resolves to the TURN server.

- **One of the methods in the TURN Server Authentication Methods section for authentication are required.**

### TURN Server Authentication Methods

There are four methods of authentication, in the order of priority below. Cloudflare's TURN service, where `--enable-cloudflare-turn=true` is set and answers, comes before all of them:

- Using the JSON configuration file authentication method with the `selkies --rtc-config-json=` option or the `SELKIES_RTC_CONFIG_JSON` environment variable. Selkies probes this file periodically, so it will automatically update the TURN authentication credentials if the JSON file is updated. **All STUN/TURN settings below are overridden if this file exists.**

- Using the TURN REST API authentication method with the `selkies --turn-rest-uri=` option or the `SELKIES_TURN_REST_URI` environment variable. Selkies probes this REST API endpoint periodically, so it will automatically update the TURN authentication credentials. Consult the **[TURN-REST](components/turn.md#turn-rest)** section for more details of this authentication method. **All other STUN/TURN credentials below are overridden if this option is provided and is valid.**

- **Note that the below two methods are only safe when the Selkies user also has legitimate control of the TURN server. Otherwise, if you maintain a multi-user environment, you are looking for the TURN REST API authentication method, right above.**

- Using traditional long-term credential authentication with a fixed username and password combination using the `selkies --turn-username= --turn-password=`, or both environment variables `SELKIES_TURN_USERNAME` and `SELKIES_TURN_PASSWORD`.

- Directly inputting the time-limited TURN shared secret credential using the `selkies --turn-shared-secret=` option or the `SELKIES_TURN_SHARED_SECRET` environment variable.

The `--turn-host=` and `--turn-port=` options or the equivalent environment variables `SELKIES_TURN_HOST` and `SELKIES_TURN_PORT` are required for traditional long-term credential authentication or time-limited TURN shared secret credential authentication, but are NOT used for the JSON configuration file authentication method and TURN REST API authentication method.

Moreover, the `--stun-host=` and `--stun-port=` STUN server options, defaulting to `stun.l.google.com` and `19302` (the default Google STUN servers), take priority for traditional long-term credential authentication or time-limited TURN shared secret credential authentication, but are NOT used for the JSON configuration file authentication method and TURN REST API authentication method. The JSON configuration file authentication method and TURN REST API authentication method takes the first STUN server received from their respective configuration file or API.

In a private network without access to the internet, pages on the same network connect without a STUN server; each connection waits 0.3 seconds for its answer at most. Where such a network has routers of its own between the page and the server, set `--stun-host=` and `--stun-port=` to your own STUN/TURN server. The browser is still given the public servers of Google and Cloudflare after yours; to name yours alone, use the JSON configuration file.

## coTURN

An open-source TURN server for Linux or UNIX-like operating systems that may be used is [coTURN](https://github.com/coturn/coturn), available in major package repositories or as an official container [`coturn/coturn:latest`](https://hub.docker.com/r/coturn/coturn).

The Selkies [coTURN](components/turn.md#coturn) image [`ghcr.io/selkies-project/selkies/coturn:main`](https://github.com/selkies-project/selkies/pkgs/container/selkies%2Fcoturn) is also included in this repository, and may be used to host your own STUN/TURN infrastructure. As this image contains additional features for identifying the external server IP in cloud environments, usage of this container is recommended.

[Pion TURN](https://github.com/pion/turn)'s `turn-server-simple` executable or [eturnal](https://eturnal.net) are recommended alternative TURN server implementations that support Windows as well as Linux or MacOS. [STUNner](https://github.com/l7mp/stunner) is a Kubernetes-native STUN and TURN deployment if Helm is possible to be used.

## Install and run coTURN on self-hosted standalone machines, cloud instances, or virtual machines

It is possible to install [coTURN](https://github.com/coturn/coturn) on your own server or PC from a package repository, as long as the listening port and the relay ports may be opened.

**1. Installation for Ubuntu or Debian-based distributions (available in EPEL for CentOS/RHEL):**

```bash
sudo apt-get update && sudo apt-get install --no-install-recommends -y coturn
```

**2. For self-hosted standalone coTURN servers, a minimal barebones configuration for `/etc/turnserver.conf` is available below**, where options are also all available as command-line options (check the [coTURN Example Configuration](https://github.com/coturn/coturn/blob/master/examples/etc/turnserver.conf) for more information)**:**

```conf
listening-ip=0.0.0.0
listening-ip=::

listening-port=3478

# Choose one (mandatory):

# When using static auth secret and/or TURN REST API authentication:
# use-auth-secret
# static-auth-secret=n0TaRealCoTURNAuthSecretThatIsSixtyFourLengthsLongPlaceholdPlace

# When using traditional long-term credential authentication:
# lt-cred-mech
# user=username1:password1
# user=username2:password2

realm=example.com

# Specify minimum and maximum ports to allocate for coTURN TURN relay ports
min-port=49152
max-port=49172

log-file=stdout
pidfile=/tmp/turnserver.pid
userdb=/tmp/turnserver.db

# Certificate paths if TURN over TLS is to be used
# cert=/etc/coturn_tls.crt
# pkey=/etc/coturn_tls.key

# Prometheus statistics
prometheus

no-software-attribute
no-rfc5780
no-stun-backward-compatibility
response-origin-only-with-rfc5780
```

`/etc/turnserver.conf` must have the lines `listening-ip=0.0.0.0`, `listening-ip=::`, and `realm=example.com` (change the realm as appropriate), and either the lines `use-auth-secret` and `static-auth-secret=n0TaRealCoTURNAuthSecretThatIsSixtyFourLengthsLongPlaceholdPlace`, or the lines `lt-cred-mech` and `user=username1:password1` are required.

For single-user environments, traditional long-term credential authentication is the easiest, but multi-user environments likely need TURN REST API authentication with a static auth secret.

**Ports specified in `listening-port=`, `min-port=`, and `max-port=` must be opened.**

It is strongly recommended to set the `min-port=` and `max-port=` parameters which specifies the relay ports (all ports between this range must be open). Add the line `no-udp-relay` if you cannot open the UDP `min-port=` to `max-port=` port ranges, or the line `no-tcp-relay` if you cannot open the TCP `min-port=` to `max-port=` port ranges. Note that the `no-udp-relay` option may not be supported with web browsers and may lead to the TURN server not working.

The `cert=` and `pkey=` options are required for using TURN over TLS/DTLS, but are otherwise optional. They should lead to the certificate and the private key from a legitimate certificate authority such as [ZeroSSL](https://zerossl.com/features/acme/) or [Let's Encrypt](https://letsencrypt.org/getting-started/) with a valid hostname which resolves to the TURN server.

**3. Enable the coTURN service:**

Modify the file `/etc/default/coturn`:

```bash
sudo nano /etc/default/coturn
# Or
sudo vi /etc/default/coturn
```

Uncomment the following line:

```bash
# From
#TURNSERVER_ENABLED=1
# To
TURNSERVER_ENABLED=1
```

After this is configured, enable the coTURN systemd service:

```bash
sudo systemctl enable coturn
sudo systemctl restart coturn
```

Consult the [coTURN Documentation](https://github.com/coturn/coturn/blob/master/README.turnserver) and [Example Configuration](https://github.com/coturn/coturn/blob/master/examples/etc/turnserver.conf) for specific usage directions.

### Deploy coTURN with Docker®

The [coTURN Container](https://github.com/selkies-project/selkies/tree/main/addons/coturn) is a reference container which provides the [coTURN](https://github.com/coturn/coturn) TURN server. Other than options including `-e TURN_SHARED_SECRET=` (required: the container refuses to start without a secret of your own), `-e TURN_REALM=`, `-e TURN_PORT=`, `-e TURN_MIN_PORT=`, and `-e TURN_MAX_PORT=`, add more command-line options in `-e TURN_EXTRA_ARGS=`.

**Read the [coTURN](components/turn.md#coturn) section to get started.**

**Alternatively**, using the official coTURN container (`--min-port` is at least `49152` and `--max-port` is at most `65535`):

For time-limited shared secret TURN authentication:

```bash
docker run --name coturn --rm -d -p 3478:3478 -p 3478:3478/udp -p 65500-65535:65500-65535 -p 65500-65535:65500-65535/udp coturn/coturn -n --listening-ip="0.0.0.0" --listening-ip="::" --realm=example.com --external-ip="$(curl -fsSL checkip.amazonaws.com 2>/dev/null || hostname -I 2>/dev/null | awk '{print $1; exit}' || echo '127.0.0.1')" --min-port=65500 --max-port=65535 --use-auth-secret --static-auth-secret=n0TaRealCoTURNAuthSecretThatIsSixtyFourLengthsLongPlaceholdPlace
```

For legacy long-term TURN authentication:

```bash
docker run --name coturn --rm -d -p 3478:3478 -p 3478:3478/udp -p 65500-65535:65500-65535 -p 65500-65535:65500-65535/udp coturn/coturn -n --listening-ip="0.0.0.0" --listening-ip="::" --realm=example.com --external-ip="$(curl -fsSL checkip.amazonaws.com 2>/dev/null || hostname -I 2>/dev/null | awk '{print $1; exit}' || echo '127.0.0.1')" --min-port=65500 --max-port=65535 --lt-cred-mech --user=username1:password1
```

**The relay ports and the listening port must all be open to the internet.**

If the TURN relay port range is wide, it may take a very long time for the containers to start up. Simply using `--network=host` instead of specifying `-p 65500-65535:65500-65535` and `-p 65500-65535:65500-65535/udp` can also be plausible.

Modify the relay ports `-p 65500-65535:65500-65535` and `-p 65500-65535:65500-65535/udp` combined with `--min-port=65500` and `--max-port=65535` after `-n` as appropriate (at least two relay ports are required per connection).

In addition, use the option `--no-udp-relay` after `-n` if you cannot open the UDP `--min-port=` to `--max-port=` port ranges, or `--no-tcp-relay` after `-n` if you cannot open the TCP `--min-port=` to `--max-port=` port ranges. Note that the `--no-udp-relay` option may not be supported with web browsers and may lead to the TURN server not working.

Consult the [coTURN Documentation](https://github.com/coturn/coturn/blob/master/README.turnserver) and [Example Configuration](https://github.com/coturn/coturn/blob/master/examples/etc/turnserver.conf) for specific usage directions.

#### TURN over TLS

In both types of containers, the `--cert=` and `--pkey=` options are required for using TURN over TLS/DTLS, but are otherwise optional. They should lead to the certificate and the private key from a legitimate certificate authority such as [ZeroSSL](https://zerossl.com/features/acme/) or [Let's Encrypt](https://letsencrypt.org/getting-started/) with a valid hostname which resolves to the TURN server.

Provide the certificate and private files to the coTURN container with `-v /my_local_path/coturncert.crt:/etc/coturn_tls.crt -v /my_local_path/coturnkey.key:/etc/coturn_tls.key` (specified paths are an example), then add the options `-e TURN_EXTRA_ARGS="--cert=/etc/coturn_tls.crt --pkey=/etc/coturn_tls.key"` for the Selkies [coTURN Container](https://github.com/selkies-project/selkies/tree/main/addons/coturn) and use the options `--cert=/etc/coturn_tls.crt --pkey=/etc/coturn_tls.key` for the official coTURN container.

Both of these containers run a current coTURN on OpenSSL 3.5 or later, which serves TURN over TLS with TLS 1.3 and so with the hybrid post-quantum key exchange (X25519MLKEM768) that current browsers and Selkies' own TURN client offer first. The coTURN embedded in the base image is the distribution's (4.6.1 on Ubuntu 26.04 and Debian 13), which serves TURN over TLS with TLS 1.2 at most and so with a classical key exchange alone; run one of the containers above where TURN over TLS should hold against later decryption by a quantum computer too. Do not set `--ec-curve-name` for this: it cannot name the hybrid group, and coTURN pins P-256 for a name it does not know. The media a relay carries is encrypted by WebRTC's own DTLS either way.

### Deploy coTURN with Kubernetes

Before you continue, [STUNner](https://github.com/l7mp/stunner) is a pretty good method to deploy a TURN or STUN server on Kubernetes if you are able to use Helm.

You are recommended to use a `ConfigMap` for creating the configuration file for coTURN.

Consult the [coTURN Documentation](https://github.com/coturn/coturn/blob/master/README.turnserver) and [Example Configuration](https://github.com/coturn/coturn/blob/master/examples/etc/turnserver.conf) for specific usage directions.

Other instructions for the configuration are same as the [Standalone Deployment](#coturn).

Use `Deployment` (with [`affinity.podAntiAffinity`](https://kubernetes.io/docs/concepts/scheduling-eviction/assign-pod-node/#inter-pod-affinity-and-anti-affinity) to distribute the coTURN server to multiple nodes) or `DaemonSet`, then use `containerPort` and `hostPort` under `ports:` to open the listening port you set in `/etc/turnserver.conf` with `listening-port=` (both TCP and UDP).

Then, all ports between `min-port=` and `max-port=` that you set in `/etc/turnserver.conf` must also be opened, but this may be skipped if `hostNetwork: true` is used instead.

**The relay ports and the listening port must all be open to the internet.**

Add the line `no-udp-relay` if you cannot open the UDP `min-port=` to `max-port=` port ranges, or the line `no-tcp-relay` if you cannot open the TCP `min-port=` to `max-port=` port ranges. Note that the `no-udp-relay` option may not be supported with web browsers and may lead to the TURN server not working.

In the configuration, under `args:`, set `-c /etc/turnserver.conf` and use the `coturn/coturn:latest` image.

The `cert=` and `pkey=` options are required for using TURN over TLS/DTLS, but are otherwise optional. Use [cert-manager](https://cert-manager.io) to issue a valid certificate from a legitimate certificate authority such as [ZeroSSL](https://zerossl.com/features/acme/) or [Let's Encrypt](https://letsencrypt.org/getting-started/) with a valid hostname which resolves to the TURN server, and mount to the paths which lead to the `cert=` and `pkey=` options.

Consult the [coTURN Documentation](https://github.com/coturn/coturn/blob/master/README.turnserver) and [Example Configuration](https://github.com/coturn/coturn/blob/master/examples/etc/turnserver.conf) for specific usage directions.
