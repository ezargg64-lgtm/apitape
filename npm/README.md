# apitape (npm wrapper)

Offline API replay proxy: record HTTP traffic to a diffable JSON tape
(secrets scrubbed by default), replay it offline, or mimic with
record-on-miss.

This package downloads the native `apitape` binary for your platform from
[GitHub Releases](https://github.com/ezargg64-lgtm/apitape/releases),
verifies its SHA-256 against `SHA256SUMS`, caches it under
`~/.cache/apitape/<version>/`, and runs it.

```bash
npx apitape record --upstream https://api.example.com --tape tapes/api.json
npx apitape replay --tape tapes/api.json
```

Set `APITAPE_BINARY=/path/to/apitape` to use a local binary instead.
Full documentation: https://github.com/ezargg64-lgtm/apitape

MIT licensed.
