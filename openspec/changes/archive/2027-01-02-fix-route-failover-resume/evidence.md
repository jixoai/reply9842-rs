# Release and deployment evidence (2027-01-02)

- Source commit: `9439a62`
- Tag: `v0.2.19` (annotated; points at `9439a62`)
- GUI: `1.0.14`, build `15`
- GitHub release assets: 15, including `reply9842-1.0.14-macos-aarch64.tar.gz`, `reply9842-1.0.14-windows-x86_64.zip`, `latest.json`, `latest.json.sig`
- Stable feed: `latest` -> version `1.0.14`
- npm: `reply9842@1.0.14` (`latest`), tarball verified; `lib/run.js` fallback `0.2.19`
- Server: `gaubee-cloud` / `reply9842-rs-server` 0.2.19, port 8444, healthz 200, ALPN `reply9842/3`, idem disk active
- Go service `reply9842-server` on 28443 remained active; not modified
