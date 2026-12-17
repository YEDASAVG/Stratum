# Notifications

Stratum checks your logs every minute against its anomaly rules. When a rule fires, it can tell you through **ntfy**, **Discord**, **Gotify**, **Slack** or any **webhook**. This works the same in Lite and Full.

- [Quick setup with one variable](#quick-setup-with-one-variable)
- [ntfy](#ntfy)
- [Discord](#discord)
- [Gotify](#gotify)
- [Generic webhook](#generic-webhook)
- [Slack](#slack)
- [Rules file](#rules-file)
- [Test that alerts arrive](#test-that-alerts-arrive)
- [How delivery works](#how-delivery-works)

## Quick setup with one variable

Each channel has an environment variable. Set it, restart Stratum, and alerts go there:

| Channel | Variables |
|---|---|
| ntfy | `STRATUM_NTFY_URL` (full topic URL), optional `STRATUM_NTFY_TOKEN` |
| Discord | `STRATUM_DISCORD_WEBHOOK_URL` |
| Gotify | `STRATUM_GOTIFY_URL` and `STRATUM_GOTIFY_TOKEN` (both required) |
| Webhook | `STRATUM_WEBHOOK_URL`, optional `STRATUM_WEBHOOK_AUTH_HEADER` |
| Slack | `SLACK_WEBHOOK_URL` |

- **docker run:** add `-e STRATUM_NTFY_URL=https://ntfy.sh/your-topic`, then recreate the container.
- **Compose:** put the line in `.env` next to `docker-compose.lite.yml` (or `docker-compose.yml` for Full, where the `anomaly` service reads them), then `docker compose up -d`.
- **Unraid template:** fill in the matching fields.

You can set several at once; every channel gets every alert. A channel set by a variable replaces any entries of the same type in the [rules file](#rules-file). Empty variables are ignored.

At startup Stratum logs one `Notifier enabled` line per channel. A bad value (a URL that is not `http://` or `https://`, a Gotify URL without its token) stops startup with a message that names the problem, so a typo never fails silently. Startup logs and error messages never show tokens, topics or webhook paths.

Every alert says which rule fired, on which service, how bad it is, and the numbers, for example:

```
[Stratum] Warning: Error Spike on nextcloud
Error count spike detected: current=42.0, expected=3.1 (threshold=15.0)
Current value: 42.00, expected: 3.10
```

Alerts do not contain your log lines. To find out what happened, open the dashboard and ask in chat.

## ntfy

[ntfy](https://ntfy.sh) sends push notifications to the ntfy phone app. Use the public server or your own.

```bash
STRATUM_NTFY_URL=https://ntfy.sh/stratum-8f3k2m9q    # server plus topic
STRATUM_NTFY_TOKEN=tk_...                            # only for protected topics
```

- **Pick a hard-to-guess topic** on the public server. Anyone who knows the topic can read your alerts.
- Subscribe to the same topic in the ntfy app first.
- Self-hosted: `STRATUM_NTFY_URL=https://ntfy.example.com/stratum`. ntfy under a sub-path (`https://example.com/ntfy/topic`) is not supported.
- The token is sent as `Authorization: Bearer <token>`. Use an access token from your ntfy server.
- Priority follows severity: critical 5 (urgent), warning 4 (high), info 3 (default). A resolved message has priority 3.

Check that your phone gets messages from that topic at all, without Stratum:

```bash
curl -d "hello from my server" https://ntfy.sh/stratum-8f3k2m9q
```

## Discord

Create a webhook in Discord: channel settings, Integrations, Webhooks, New Webhook, Copy Webhook URL.

```bash
STRATUM_DISCORD_WEBHOOK_URL=https://discord.com/api/webhooks/123456/abcdef...
```

- Alerts arrive as an embed from "Stratum", coloured by severity, with the service and severity as fields.
- Mentions are turned off, so log text can never ping `@everyone` or anyone else.
- The webhook URL is a secret: anyone with it can post to your channel.

## Gotify

In Gotify, create an application (Apps, Create Application) and copy its token.

```bash
STRATUM_GOTIFY_URL=https://gotify.example.com
STRATUM_GOTIFY_TOKEN=AbCdEf123456
```

- Both are required. Setting only one stops startup with a message saying which is missing.
- Stratum posts to `<url>/message`, so Gotify under a sub-path (`https://example.com/gotify`) works.
- The token goes in the `X-Gotify-Key` header, never in the URL.
- Priority follows severity: critical 8, warning 5, info 2. A resolved message has priority 2.

## Generic webhook

For Home Assistant, n8n, Node-RED, your own script, or anything else that takes an HTTP POST.

```bash
STRATUM_WEBHOOK_URL=https://example.com/hooks/stratum
STRATUM_WEBHOOK_AUTH_HEADER=Bearer my-secret      # optional, sent as the Authorization header
```

Stratum sends `POST` with `Content-Type: application/json` and this body (version 1):

```json
{
  "version": 1,
  "source": "stratum",
  "event": "alert.firing",
  "alert_id": "8c6e1f2a-3b4c-4d5e-8f90-123456789abc",
  "rule": "Error Spike",
  "service": "nextcloud",
  "severity": "warning",
  "message": "Error count spike detected: current=42.0, expected=3.1 (threshold=15.0)",
  "current_value": 42.0,
  "expected_value": 3.1,
  "fired_at": "2026-12-16T10:00:00Z"
}
```

- `event` is `alert.firing` or `alert.resolved`. Resolved messages have `current_value` and `expected_value` set to `null`.
- `severity` is `info`, `warning` or `critical`.
- Any `2xx` answer counts as delivered. Redirects are not followed (a `3xx` counts as a failure), so headers never reach another host.

For more than one header, use the [rules file](#rules-file):

```toml
[[notifiers]]
type = "webhook"
url = "https://example.com/hooks/stratum"
headers = { Authorization = "Bearer my-secret", X-Source = "homelab" }
```

A `Content-Type` header there replaces the JSON one. The same header twice is an error.

## Slack

```bash
SLACK_WEBHOOK_URL=https://hooks.slack.com/services/T000/B000/XXXX
```

This works as in v0.2.0: it turns on the `[slack]` section of the rules file with this URL. Create the URL as an [incoming webhook](https://api.slack.com/messaging/webhooks) in Slack.

## Rules file

The variables cover most setups. The rules file adds the rest: several channels of one type, per-channel severity filters, resolved messages, and your own rules.

**Where it is:**

- **Lite:** `/data/anomaly-rules.toml` if it exists, otherwise the bundled default. `ANOMALY_CONFIG` points at another file.
- **Full:** `config/anomaly-rules.toml` in the Stratum folder (mounted read-only into the `anomaly` service). Restart with `docker compose restart anomaly` after editing.

**Lite: put your own copy in place.** Start from the bundled file:

```bash
docker cp stratum:/app/config/anomaly-rules.toml ./anomaly-rules.toml
# edit it, then:
docker cp ./anomaly-rules.toml stratum:/data/anomaly-rules.toml
docker restart stratum
```

With a host folder mounted at `/data`, edit the file there directly. The startup log says which file it read: `Anomaly rules loaded source=/data/anomaly-rules.toml`.

**Channels** are `[[notifiers]]` entries:

```toml
[[notifiers]]
type = "ntfy"
name = "phone"                  # shown in logs (default: the type)
url = "https://ntfy.sh"         # server only (default https://ntfy.sh)
topic = "stratum-8f3k2m9q"
# token = "tk_..."
min_severity = "warning"        # info (default), warning or critical
notify_resolved = true          # also send a message when the alert clears (default false)

[[notifiers]]
type = "discord"
webhook_url = "https://discord.com/api/webhooks/..."

[[notifiers]]
type = "gotify"
url = "https://gotify.example.com"
token = "AbCdEf123456"

[[notifiers]]
type = "webhook"
url = "https://example.com/hooks/stratum"
headers = { Authorization = "Bearer ..." }

[[notifiers]]
type = "slack"
webhook_url = "https://hooks.slack.com/services/..."
```

- `min_severity` and `notify_resolved` work on every type. Channels set by variables use `info` and `false`.
- Unknown keys in a `[[notifiers]]` entry are an error, so a typo stops startup instead of being ignored.

**Rules** are `[[rules]]` entries. The default file has two:

- **Error Spike** (on): fires when a service's errors in the last 5 minutes are well above its usual level over the last hour. `sensitivity` is `low`, `medium` (default) or `high`. A quiet service needs a real burst to fire (with no history, more than 15 errors in 5 minutes), so a single error does not page you.
- **Service Down** (off): fires when a service logs fewer than 5 lines in 5 minutes. Put your own service names in `services` before you turn it on.

`check_interval_seconds` (default 60) sets how often rules run, and each rule's `cooldown_minutes` how long to wait before alerting again for the same service.

## Test that alerts arrive

The default Error Spike rule waits for a real spike, so add a temporary rule that fires on a single error from a test service.

**1. Set a channel** (one of the variables above) and restart Stratum. Check the log for `Notifier enabled`.

**2. Add a test rule.** In Lite, copy the rules file out (see [Rules file](#rules-file)), add this at the end, copy it back and restart. In Full, add it to `config/anomaly-rules.toml` and run `docker compose restart anomaly`.

```toml
# Temporary: fires on any error from the service "alert-test".
[[rules]]
name = "Notification test"
enabled = true
services = ["alert-test"]

[rules.detection]
type = "threshold"
metric = "error_count"
operator = ">"
value = 0.0
window_minutes = 5

[rules.alert]
severity = "warning"
cooldown_minutes = 60
```

**3. Send one error** (add `-H "X-API-Key: ..."` if a key is set):

```bash
curl -X POST http://localhost:3000/api/logs \
  -H "Content-Type: application/json" \
  -d '{"message": "notification test", "level": "error", "service": "alert-test"}'
```

**4. Wait up to a minute.** You get `[Stratum] Warning: Notification test on alert-test`. The log shows `Detected anomalies rule=Notification test`, and either nothing more (delivered) or `Failed to send alert notification` with the reason, for example an HTTP status from the service or a connection timeout.

**5. Remove the test rule.** In Lite, either copy back a file without it, or delete your copy to return to the default rules: `docker exec stratum rm /data/anomaly-rules.toml && docker restart stratum`.

If the send fails with a timeout, the container probably cannot reach that address: check DNS and firewall rules from Docker's network, or try the address with `curl` from another container.

## How delivery works

- Each channel has 10 seconds per message (5 to connect).
- If a channel fails, Stratum tries it again on the next check, every minute, until it works or the alert clears. Channels that already got the alert are not sent it twice.
- After a channel received an alert, the rule's `cooldown_minutes` starts: the same rule and service do not alert again until it has passed.
- When an alert clears, channels with `notify_resolved = true` that got the alert receive a resolved message. Resolved messages are not retried.
- With no channels set, alerts only appear in Stratum's own log.

Email alerts are not built in yet ([#36](https://github.com/YEDASAVG/Stratum/issues/36)). Until then, the webhook can feed a tool that sends mail, such as n8n or Home Assistant.
