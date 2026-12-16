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

- Set `LOGAI_API_KEY` before exposing the API beyond localhost. Without it, the API accepts
  requests from anyone who can reach it.
- Keep ClickHouse, Qdrant and NATS on a private network. The default `docker-compose.yml`
  is meant for local use.
