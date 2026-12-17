---
title: "Your first alert"
description: "Create a monitor, trigger a notification and inspect the webhook."
---

The [quick start](quick-start.md) ends with Struct running and one trace in it. This page goes on
from there: it makes a monitor, makes it fire, and receives the alert at a webhook receiver on your
own computer. It takes about fifteen minutes, four of them waiting for Struct's checks.

You need the shell variables the quick start set (`STRUCT_URL`, `ADMIN_KEY` and `INGEST_KEY`), its
`struct-data` volume (skip the quick start's last step, which removes it), and `openssl`.

## How Struct reaches a webhook

Struct sends a webhook alert as an HTTPS `POST`, and by default only to addresses on the public
internet. It refuses `http://` addresses, and `localhost` whatever you set. So a receiver on your
own computer needs:

- a certificate from a certificate authority that you give Struct with `STRUCT_WEBHOOK_CA_FILE`;
- an address Struct can reach: here, a Docker network that Struct and the receiver share;
- that address allowed with `STRUCT_WEBHOOK_ALLOWED_NETWORKS`.

Allow only the receiver's own address. Anyone who may make monitors (the administrator key, or an
API key with `monitors:write`) can send alerts to any address you allow.

A receiver on the public internet, with a certificate from a public authority, needs none of this:
skip to [step 4](#4-make-a-notification-group), put your receiver's URL in the group, and read your
receiver's own log wherever this page runs `docker logs webhook-receiver`.

## 1. Make a certificate for the receiver

Make a certificate authority for this test only, and use it to sign a certificate for the name
Struct will call the receiver by, `webhook-receiver`:

```bash
mkdir struct-alerts && cd struct-alerts
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=Struct alert test CA" \
  -keyout ca.key -out ca.pem
openssl req -newkey rsa:2048 -nodes -subj "/CN=webhook-receiver" \
  -keyout receiver.key -out receiver.csr
openssl x509 -req -in receiver.csr -CA ca.pem -CAkey ca.key -set_serial 1 -days 30 \
  -extfile <(printf 'subjectAltName=DNS:webhook-receiver\nextendedKeyUsage=serverAuth\n') \
  -out receiver.pem
chmod 644 ca.pem
rm ca.key receiver.csr
```

`ca.pem` is the authority Struct will trust. Struct runs as user 10001 in its container, so the
file must be readable by everyone. `receiver.pem` and `receiver.key` are the receiver's certificate
and key. The authority's own key is deleted, so nothing else can be signed with it.

## 2. Start a receiver

This stand-in prints the signature and the body of each alert it gets, and answers `200`. Python's
server adds a line for each request, such as `"POST /struct HTTP/1.1" 200 -`, which `docker logs`
may show before or after the alert. Save it as `receiver.py`:

```python
import http.server
import json
import ssl


class Receiver(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        print("X-Struct-Signature:", self.headers.get("X-Struct-Signature"), flush=True)
        print(json.dumps(json.loads(body), indent=2), flush=True)
        self.send_response(200)
        self.end_headers()


server = http.server.HTTPServer(("", 8443), Receiver)
tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
tls.load_cert_chain("/receiver/receiver.pem", "/receiver/receiver.key")
server.socket = tls.wrap_socket(server.socket, server_side=True)
server.serve_forever()
```

Start it on a Docker network of its own, with the official Python image, and read its address
there:

```bash
docker network create struct-alerts
docker run -d --name webhook-receiver --network struct-alerts \
  -v "$PWD":/receiver:ro python:3.13-slim python /receiver/receiver.py
RECEIVER_IP=$(docker inspect -f '{{(index .NetworkSettings.Networks "struct-alerts").IPAddress}}' webhook-receiver)
echo "$RECEIVER_IP"
```

## 3. Run Struct with the two settings

Struct reads its settings when it starts, so remove the container and run it again with the same
volume. The volume keeps your keys and your telemetry.

```bash
docker stop struct && docker rm struct
docker run -d --name struct --network struct-alerts -p 127.0.0.1:8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct \
  -v "$PWD/ca.pem":/etc/struct/webhook-ca.pem:ro \
  -e STRUCT_WEBHOOK_CA_FILE=/etc/struct/webhook-ca.pem \
  -e STRUCT_WEBHOOK_ALLOWED_NETWORKS="$RECEIVER_IP" \
  struct
until curl -sf $STRUCT_URL/readyz > /dev/null; do sleep 1; done
```

## 4. Make a notification group

A notification group lists where alerts go. This one holds the receiver, with a secret that Struct
signs each alert with:

```bash
cat > group.json <<'EOF'
{"name": "First alert",
 "destinations": [
   {"type": "webhook",
    "config": {"url": "https://webhook-receiver:8443/struct",
               "hmacSecret": "a-long-random-secret"}}
 ]}
EOF
GROUP_ID=$(curl -s -X POST $STRUCT_URL/api/notification-groups/ \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  --data-binary @group.json | jq -r .id)
echo "$GROUP_ID"
```

If it prints `null`, Struct refused the group: run the `curl` command again without `| jq -r .id`
to see why. `422` with `"Invalid value."`, or `400` with a message that names the host, means
Struct will not send to that address: check steps 1 to 3. Then send the group a test alert:

```bash
curl -s -X POST $STRUCT_URL/api/notification-groups/$GROUP_ID/test \
  -H "Authorization: Bearer $ADMIN_KEY" | jq .
docker logs webhook-receiver
```

The answer says `"ok": true` for the group and for its one result, whose `target` is
`webhook-receiver:8443`. The receiver's log shows the test alert, `[Test] First alert` with the
severity `info`, after its `X-Struct-Signature`. A test that reaches the receiver shows that alerts
will reach it too.

The stand-in prints the signature without checking it. A receiver of your own should check it on
the raw body, before it parses it: see [Check the signature](monitors-and-alerts.md#check-the-signature).

## 5. Make a monitor

This monitor fires when the service `checkout` has a failed span in a minute:

```bash
cat > monitor.json <<EOF
{"name": "Checkout errors",
 "severity": "critical",
 "sourceType": "condition",
 "sourceConfig": {"condition": {
   "version": "struct-condition/1",
   "kind": "monitor",
   "window": "1m",
   "cadence": "1m",
   "queries": [{"name": "errors", "signal": "traces", "aggregation": "count()",
                "filter": "service.name = 'checkout' AND status = 'error'"}],
   "detect": {"kind": "threshold", "on": "errors", "op": ">", "value": 0},
   "presentation": {"headline": "checkout had {value} failed spans in a minute",
                    "subject": "checkout"}
 }},
 "notificationGroupIds": ["$GROUP_ID"]}
EOF
MONITOR_ID=$(curl -s -X POST $STRUCT_URL/api/monitors/ \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  --data-binary @monitor.json | jq -r .id)
echo "$MONITOR_ID"
```

Struct needs a `presentation` in a new condition monitor: without one, it answers `400` with the
code `presentation_required` and a `suggestedPresentation` you can use as it is. A Slack alert
card shows the presentation, as Struct's hosted service's does; the webhook alerts on this page are
written from the monitor's name, description and threshold.
[Monitors and alerts](monitors-and-alerts.md#3-make-a-monitor) explains every field.

## 6. Make it fire

Send three failed spans of `checkout`, five seconds apart:

```bash
for i in 1 2 3; do
  START=$(( $(date +%s) * 1000000000 ))
  curl -s -X POST $STRUCT_URL/v1/traces \
    -H "x-struct-ingest-key: $INGEST_KEY" \
    -H 'Content-Type: application/json' \
    --data-binary @- <<EOF
{"resourceSpans": [{
  "resource": {"attributes": [
    {"key": "service.name", "value": {"stringValue": "checkout"}}
  ]},
  "scopeSpans": [{"spans": [{
    "traceId": "$(printf '%032x' "$START")",
    "spanId": "$(printf '%016x' "$(( START + i ))")",
    "name": "POST /checkout",
    "kind": 2,
    "startTimeUnixNano": "$START",
    "endTimeUnixNano": "$(( START + 250000000 ))",
    "status": {"code": 2, "message": "card declined"}
  }]}]
}]}
EOF
  echo
  sleep 5
done
```

Struct waits for late telemetry before it checks a minute: 150 seconds with the default settings
(see [When alerts arrive](monitors-and-alerts.md#when-alerts-arrive)). Wait for the firing, which
takes about three minutes:

```bash
until curl -s $STRUCT_URL/api/monitors/$MONITOR_ID/firings \
    -H "Authorization: Bearer $ADMIN_KEY" | jq -e '.firings | length > 0' > /dev/null; do
  sleep 10
done
curl -s $STRUCT_URL/api/monitors/$MONITOR_ID/firings \
  -H "Authorization: Bearer $ADMIN_KEY" | jq '.firings[0] | {state, startedAt, queryValue}'
docker logs webhook-receiver
```

The firing's `state` is `firing`, and its `queryValue` is the number of failed spans in the minute
Struct checked: `3.0` when that minute holds exactly the three spans sent above. Struct picks the
moment of a monitor's first check at random within its first minute, so the three spans can fall
across two checked minutes, and the quick start's failed span counts too when it falls in the same
minute; then the number differs. `docker logs` prints everything the receiver has printed so far:
the test alert, then the alert, with `"status": "firing"` and the label `"state": "firing"`, in the
format [What a firing looks like](monitors-and-alerts.md#webhook) shows. Its summary is the monitor's name
and state, `Checkout errors [firing]`, not the presentation's headline.

## 7. See the all-clear

No more failures came, so the next minute Struct checks ends the firing, and Struct sends an
all-clear about a minute after the alert (two, if the three spans fell across two minutes):

```bash
until curl -s $STRUCT_URL/api/monitors/$MONITOR_ID/firings \
    -H "Authorization: Bearer $ADMIN_KEY" | jq -e '.firings[0].state == "resolved"' > /dev/null; do
  sleep 10
done
docker logs webhook-receiver
```

The log now holds a third alert, the all-clear: the same alert with `"status": "resolved"`, the label
`"state": "resolved"`, the summary `Checkout errors [resolved]`, and `endsAt` set to when the firing
ended, as [What an all-clear looks like](monitors-and-alerts.md#what-an-all-clear-looks-like) shows.

## Slack and PagerDuty

Slack and PagerDuty are on the public internet with public certificates, so they need neither
setting of step 3. Both work only through notification groups: a monitor's own `deliveryConfigs`
take webhooks only.

- **Slack** needs your own Slack app with the `chat:write` scope (and `files:write` and `files:read`
  for the alert card's chart), its bot token (`xoxb-...`), the
  app invited to the channel, and the channel's ID, such as `C0123ABCDE`: a name such as `#alerts`
  is refused. See [Slack destinations](monitors-and-alerts.md#slack-destinations). The monitor on
  this page gets an alert card there, which [Slack](monitors-and-alerts.md#slack) describes: it is
  closed in place on the all-clear, and while the firing lasts it changes only at a reminder, 4
  hours after the alert at the soonest.
- **PagerDuty** needs the Events API v2 routing key of the service to page, and its region, `us` or
  `eu`. See [PagerDuty destinations](monitors-and-alerts.md#pagerduty-destinations).

Put the destination in a group's `destinations`, then test the group as in step 4.

## Clean up

This removes what this page and the quick start made:

```bash
docker rm -f struct webhook-receiver
docker network rm struct-alerts
docker volume rm struct-data
cd .. && rm -r struct-alerts
rm trace.json query.json
```

If you used a receiver of your own and skipped steps 1 to 3, there is no receiver container, network
or `struct-alerts` folder to remove: run only `docker rm -f struct`, `docker volume rm struct-data`
and `rm trace.json query.json group.json monitor.json`.
