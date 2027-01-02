This package is a dependency of [rqbit](https://github.com/ikatson/rqbit) torrent client.
It can be used by itself too. See more [at the rqbit Github page](https://github.com/ikatson/rqbit).

## Local patch notice

- Upstream: <https://github.com/ikatson/rqbit> / crates.io `librqbit-dht` `9.1.0`
- License: Apache-2.0 (see `LICENSE-APACHE`)
- Patch: removed the unmaintained `chrono` dependency (RUSTSEC-2026-0543) in favor of `time`.
- Detection: CI runs `scripts/check_vendor_patches.py`; if upstream bumps this crate's
  version or the path patch stops applying, the check fails. See `vendor/PATCHES.md`.
