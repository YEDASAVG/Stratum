# Security policy

## Reporting a vulnerability

Please do not open a public issue for security problems.

Report them privately through GitHub:
[Report a vulnerability](https://github.com/YEDASAVG/Stratum/security/advisories/new).

Include what you found, how to reproduce it, and the version or commit you tested.
You can expect a first reply within 7 days. Fixes are released as soon as they are ready,
and reporters are credited in the release notes unless they prefer otherwise.

## Supported versions

Stratum is pre-1.0. Security fixes go into the latest release only.

## Running Stratum safely

### Login and network

- Set `LOGAI_API_KEY` before exposing Stratum beyond your own network. Without it, anyone
  who can reach the port can read your logs, send logs and use chat.
- Use a long random key (`openssl rand -hex 24`), never a word or phrase. In Lite, after 10
  wrong keys from one address within a minute, wrong keys from it get `429` for a minute, but
  the right key always works. That keeps a shared address (a reverse proxy) from locking out
  real users, and it also means the limit does not stop guessing: only the key's length does.
  Lite warns at startup about keys shorter than 16 characters.
- Lite browsers log in with HTTP Basic auth (any user name, the key as password), which sends
  the key with every request. Use it only over HTTPS (a reverse proxy with TLS) or a VPN when
  you reach Stratum from outside your network. Plain HTTP is only reasonable on a network you
  trust.
- Keep ClickHouse, Qdrant and NATS on a private network. They have no passwords in the
  default `docker-compose.yml`, which is meant for local use.

### Host names and DNS rebinding

A DNS rebinding attack makes a web page you visit point its own name at a server on your
network, so your browser can read that server's answers. Lite only answers to host names a
rebinding page cannot use: IP addresses, `localhost`, single-label names (`tower`) and names
ending in `.local`, `.lan`, `.home`, `.home.arpa`, `.internal` or `.localdomain`. Any other name
(a reverse proxy or Tailscale name) must be listed in `STRATUM_ALLOWED_HOSTS`, or it gets a
403. A request with the right key skips the check, because a rebinding page cannot know the
key. Lite also refuses cross-site API calls (`Sec-Fetch-Site`), so other sites cannot use your
browser to reach its API. In Full, the dashboard does the same with `DASHBOARD_ALLOWED_HOSTS`.

### Docker socket

Lite reads container logs through the Docker socket, and the Full stack's collector does the
same. **Access to the socket is equal to root on the host,** and mounting it with `:ro` does
not change that: it only protects the socket file, not the API behind it. The collector only
sends `GET` requests (a test fails if it sends anything else), but a compromised Stratum with
the socket could control Docker.

To limit that, use the socket proxy override, which allows only the read-only calls the
collector needs and gives Stratum no socket at all:

```bash
docker compose -f docker-compose.lite.yml -f docker-compose.lite-proxy.yml up -d
```

Or leave the socket out (`STRATUM_COLLECT=off`) and send logs over HTTP. See
[docs/lite.md](docs/lite.md#docker-socket-access).

### Container

The Lite and Full images run as an unprivileged user (uid 10001). The Lite entrypoint starts as
root only to give the data folder to that user and join the Docker socket's group, then drops
root, clears inherited capabilities and sets no-new-privileges.
