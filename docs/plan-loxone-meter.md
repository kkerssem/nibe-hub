# Plan: measured heat pump electricity from the Loxone meter

Status: proposal, nothing built yet (branch `loxone-meter`).

## Goal

Since 2026-12-20 15:21 a dedicated kWh meter on the heat pump's own breaker group feeds the Loxone Miniserver as the Meter control **"Nibe S735C"** (Utility Room). nibe-hub should store that measurement next to the pump's own data and use it for the COP, instead of the pump's own power estimate.

Why it matters: over the first 1.5 hours the meter measured 0.62 kWh while the pump's own power reading (point 22130) added up to 0.555 kWh. The pump under-reports by about 10%, so every COP nibe-hub shows today is about 10% too optimistic.

## Overview

```
                    mDNS: miniserver.local → 192.168.20.12
                                 │
NIBE :8443 ──GET /points──▶ nibe-collector ──(changes only)──▶ nibe.db ◀── nibe-mcp (read-only)
                                 │
                                 └──HTTPS GET (read-only user)──▶ Miniserver :443
                                    https://192-168-20-12.504f94a1274b.dyndns.loxonecloud.com
                                    (connected straight to the LAN IP, no DNS lookup)
```

- The collector stays the only writer, and it only sends GET requests to the Miniserver, the same as to the pump.
- Everything is optional. Without the `LOXONE_*` settings the collector behaves exactly as it does now.

## 1. Finding the Miniserver: mDNS

Checked on the LAN on 2026-12-20:

| What | Value |
|---|---|
| mDNS services | `miniserver HTTPS._https._tcp.local.` (port 443) and `miniserver HTTP._http._tcp.local.` (port 80) |
| Host | `miniserver.local.` → **192.168.20.12** (A record, TTL 120 s) |
| TXT records | none |

Plan:
- At startup the collector resolves `miniserver.local` via mDNS with the pure-Rust crate `mdns-sd`, which uses multicast on 224.0.0.251:5353 and needs no system daemon. The name comes from `LOXONE_MDNS_NAME` (default `miniserver.local`).
- The IP is cached. A new lookup only happens when the Miniserver can't be reached (a connection error or timeout, not a 401/404), at most once a minute. A DHCP change is then picked up within one poll.
- `LOXONE_HOST=192.168.20.12` skips mDNS entirely, as a fallback if multicast doesn't get through, for example from inside the RB5009 container.

### Identity check

mDNS isn't authenticated: any device on the LAN could announce itself as `miniserver.local`. That's harmless, because the TLS step below checks a certificate that only the real Miniserver has. The mDNS answer only tells the collector where to connect, and the certificate proves who is there.

## 2. HTTPS to the internal IP

Loxone gives every Miniserver a publicly trusted wildcard certificate for `*.<serial>.dyndns.loxonecloud.com`. The name `<ip-with-dashes>.<serial>.dyndns.loxonecloud.com` resolves to that IP. For this Miniserver, `192-168-20-12.504f94a1274b.dyndns.loxonecloud.com` resolves to 192.168.20.12.

Checked on 2026-12-20:

| Item | Result |
|---|---|
| Certificate subject | `CN=*.504f94a1274b.dyndns.loxonecloud.com` (SAN identical) |
| Chain | Let's Encrypt YR2 → ISRG Root YR → cross-signed by ISRG Root X1 |
| Validity | 2026-10-23 to 2027-01-21; Loxone renews it automatically |
| Verification | `Verify return code: 0 (ok)` with hostname check, connecting straight to 192.168.20.12 |
| Firmware | 17.3.12.11 (`/jdev/cfg/apiKey`, no sign-in needed), `httpsStatus: 1` |

Plan:
- **The URL:** the collector builds `https://<a-b-c-d>.<serial>.dyndns.loxonecloud.com` from the discovered IP and `LOXONE_SERIAL` (`504F94A1274B`, case doesn't matter).
- **No DNS lookup:** reqwest's `resolve(host, ip:443)` connects straight to the LAN IP. The external DNS isn't used, so this keeps working without internet, and the TLS name check still applies to the full hostname.
- **Normal certificate check, no pinning:** the certificate is checked against the standard CA store. The image already has Alpine's `ca-certificates.crt`, which includes ISRG Root X1. There's no fingerprint pinning, because the certificate renews every few months.
- **Serial check:** dropped while building. The certificate is a wildcard for the serial, so a wrong `LOXONE_SERIAL` already fails the TLS check; the error message then points at `LOXONE_SERIAL`.
- **TLS stack:** rustls with ring, already a dependency. Only the Loxone client gets the CA root store; the pump client keeps its pinned certificate.

## 3. Signing in and reading the meter

- **Sign-in method:** the Miniserver answers state requests without credentials with `401` and `WWW-Authenticate: Basic`. Basic auth over the TLS connection above is enough, so Loxone's token sign-in isn't needed.
- **A read-only user:** you create a dedicated Loxone user (for example `nibe-hub`) that has rights to this one meter only. Its password goes in `.env` and the router app's settings. It's never logged.
- **What to read:** the control is uuid `21cbdbf6-0003-ce89-ffff8d4e3d0e32ae`, set in `LOXONE_METER_UUID`, so renaming it in Loxone doesn't matter.
- **Request format (confirmed on 2026-12-20):** `GET /jdev/sps/io/<uuid>/all` returns every output of the Meter block in one response, verbatim in [testdata/loxone_meter_all.json](../testdata/loxone_meter_all.json):
  - `"Code": "200"` means success; anything else is an error.
  - Outputs come as `"outputN": {"name": …, "value": …}`. The parser looks outputs up by **name**, not by number:
    - `Pf`: power in kW
    - `Mrc`: meter reading for consumption in kWh, cumulative
  - The per-state uuids (`actual`, `total`) answer `404`, so they can't be requested on their own.
- **Internal vs external rights:** the Miniserver only counts clients on its own network (192.168.20.0/24) as internal.
  - With internal-only rights, a request from the Mac (192.168.10.x) got `403`. With external rights added, the same request got `200`.
  - The RB5009 app (192.168.20.22) is internal, so in production the nibe-hub user only needs **internal** rights to this one block. The external right is only for testing from the Mac, and gets removed afterwards.
  - The user also needs the **Web/Apps** right. Without it, the correct password gives `401`.
- **When:** in the same round as the pump's full poll, every 60 s by default. A failure is logged and stored as a failed round for the meter only; the pump data still gets stored.

## 4. Storage: two extra points

Like smart mode (-1) and aid mode (-2), the meter becomes extra points with negative ids, so they never collide with the pump's ids:

| id | Title | Stored as | Divisor | Unit |
|---|---|---|---|---|
| -3 | Measured power (Loxone meter) | W | 1000 | kW |
| -4 | Measured energy (Loxone meter) | Wh | 1000 | kWh |

- As now, only changes are stored. `coverage` shows gaps when the Miniserver isn't reachable.
- The points get a catalogue entry with a description of where they come from. `list_points`, `current` and `series` then work for them without extra code.
- `status` gets one extra line: when the meter was last read successfully, and whether the Miniserver was found via mDNS or `LOXONE_HOST`.

## 5. COP from measured electricity

As built: the measured figures are **added next to** the pump's own, not swapped in, so nothing that reads the existing columns changes.

- **`cop` and `/api/cop`:** two new columns.
  - `elec_measured_kwh`: the increase of point -4, only where the meter covers more than 90% of the bucket. The meter is a counter, so a short gap loses nothing.
  - `cop_measured`: `heat_kwh / elec_measured_kwh`.
  - The old `elec_unit_kwh`/`cop_unit` stay. A note says when no meter is configured.
- **`/api/energy`:** `measured_kwh` and `measured_hours` count the meter over the same hours as the pump's hourly log, for hours the meter covered for at least 90%.
- **Dashboard:**
  - A period uses the meter's kWh when the meter measured **every** hour with a log value, split between heating and hot water in the pump's own proportions. Otherwise it keeps the pump's booking, marked ≈.
  - Tiles say whether the electricity is *(meter)*, *(partly meter)* or *(NIBE)*.
  - The power tile shows the meter's kW, falling back to 22130, and the "compressor / whole unit" tile shows both.
  - The electricity totals per day use the meter for days it covered.
- **No `mixed` per bucket:** a bucket where the meter starts partway through keeps the pump's figure. That only affects 2026-12-20.

## 6. Settings

| Setting | Required | Example / default |
|---|---|---|
| `LOXONE_SERIAL` | yes, turns the feature on | `504F94A1274B` |
| `LOXONE_USER` / `LOXONE_PASS` | yes | read-only user |
| `LOXONE_METER_UUID` | yes | `21cbdbf6-0003-ce89-ffff8d4e3d0e32ae` |
| `LOXONE_MDNS_NAME` | no | `miniserver.local` |
| `LOXONE_HOST` | no | skips mDNS, e.g. `192.168.20.12` |

The MikroTik app definition (`mikrotik/nibe-hub.yaml`) and `tools/make_app_yaml.py` get the same settings, left empty.

## 7. Risks and checks

- **mDNS from the RB5009 container:** the app's VETH is on the LAN bridge, the same subnet as the Miniserver (192.168.20.0/24). Link-local multicast is normally flooded even with IGMP snooping, but this is the first thing to test on the router. If it fails, use `LOXONE_HOST`.
- **Loxone Cloud DNS:** not needed, because of the direct connection to the IP. The certificate only has to be valid, and Loxone renews it.
- **Firmware updates:** a firmware update could change the response format. The parser will fail with a clear error, and the pump data keeps flowing.
- **Load:** one small HTTPS request a minute, negligible for the Miniserver.

## 8. Work and tests

1. `nibe-core`: catalogue entries for -3/-4, and a parser for the Loxone response, with tests on a verbatim response.
2. `nibe-collector`: settings, mDNS lookup with caching and re-lookup, the Loxone client with CA verification and `resolve()`, the serial check, and the poll in the full round.
3. `nibe-core` analysis: the meter-or-estimate choice in `cop_table` and `energy_table`, with tests for full, partial and missing meter data.
4. `nibe-mcp`: the `status` line, tool descriptions, dashboard labels and the power tile.
5. README, MikroTik YAML, `make_app_yaml.py`.
6. Test locally with Apple Containers, then on the RB5009 (mDNS first).

## Open items for you

- ~~Create the read-only Loxone user~~: done. `nibe-hub` has Web/Apps and rights to the "Nibe S735C" block only.
- Remove the user's **external** right once local testing on the Mac is done; the RB5009 only needs internal.
- Check the RB5009 bridge for IGMP snooping or multicast filtering, if the mDNS test there fails. mDNS already crosses from 192.168.20.x to the Mac's 192.168.10.x, so the router passes the announcements on.
