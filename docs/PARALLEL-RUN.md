# Running two server versions side by side

This repository ships `r9842-server` (wire v3, ALPN `reply9842/3`). It can run
next to an existing `reply9842` server (wire v1/v2) on the same host without
touching the older service or its state.

## Isolation checklist

- Use a distinct service name and binary/data paths for each version.
- Give the new server its own TCP/UDP port; release tags do not share ALPN
  identifiers, so clients of one version cannot connect to the other.
- Either use a separate certificate or a certificate covering both service
  names. Never modify the existing service's certificate files in place.
- Keep separate dictionary and idempotency directories: their on-disk format is
  internal to each build.
- Point each client at exactly one server version; wire v3 requires ALPN
  `reply9842/3` and does not fall back to v1/v2.

## Verification

Check the new listener, health endpoint (when enabled) and recent logs with the
service manager on the host. Verify the older service is still active and still
listening on its own port before and after the rollout.

Roll back by restoring the previous binary and restarting only the new service;
the older service and its state remain untouched.
