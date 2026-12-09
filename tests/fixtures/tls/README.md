Test-only certificates for `tests/flight_tls_scheme_test.rs`. They protect nothing.

- `ca.pem`: a self-signed test CA (its key was discarded after signing).
- `server.pem` / `server.key`: issued by the CA for `localhost` and `127.0.0.1`.
- `client.pem` / `client.key`: issued by the CA for client authentication (mTLS).

All are P-256 and valid for 100 years from 2026-12-03.
