# Optional mTLS monitor protocol

SeaWorld's embedded engine remains the storage authority. An optional
`mtls-monitor` Cargo feature adds a separate, read-only health endpoint; it does
not expose documents, queries, backups, restore, or mutations. The feature is
off by default and adds no network listener to existing applications.

## Security boundary

- TLS 1.3 is the only enabled protocol version. There is no plaintext or TLS
  fallback.
- The server requires a client certificate chaining to its configured CA.
  After chain validation, it authorizes the leaf certificate by its SHA-256
  fingerprint. No bearer token or shared admin credential is used.
- The client validates the server chain and the configured DNS/IP SAN through
  rustls. The server-side identity allowlist can be atomically replaced to
  revoke a client or overlap old and new fingerprints during certificate
  rotation. Replacing the CA bundle requires a controlled server restart.
- On Unix, private-key files with group/other permission bits are rejected.
  Windows ACLs are not programmatically verified by this module; operators
  must restrict key-file access to the service identity before using it there.
- PEM files are limited to 1 MiB and checked against both their opened-file
  metadata and the number of bytes actually read, so growth or truncation while
  loading is rejected. Temporary private-key PEM bytes are zeroized after
  parsing.
- The listener defaults to `127.0.0.1:8721`. A non-loopback bind requires the
  caller to set `allow_non_loopback`; this only binds a socket and does not
  create firewall rules or publish a container port.
- The server uses a fixed worker pool, a bounded accepted-socket queue,
  per-socket read/write timeouts, a 4 KiB frame limit, and a per-certificate
  request limit. Queue overflow closes the newly accepted connection. Shutdown
  drops queued sockets and waits only for active handlers to reach their I/O
  deadlines.
- Responses contain only protocol/API versions, operation, request ID, and an
  aggregate health state. TLS material and certificate fingerprints are never
  included in server responses or logs by this module.

## Protocol v1

Each TLS connection carries one request and one response, then closes. Frames
use a four-byte unsigned big-endian body length followed by a body. Both sides
reject empty frames and bodies larger than 4,096 bytes before allocating based
on the declared size.

Request body:

| Field | Size | Meaning |
| --- | ---: | --- |
| Protocol version | 1 byte | `1` |
| Operation | 1 byte | `1` health, `2` readiness |
| Request-ID length | 1 byte | 1–128 bytes |
| Request ID | variable | Printable ASCII, echoed unchanged |

Response body:

| Field | Size | Meaning |
| --- | ---: | --- |
| Protocol version | 1 byte | `1` |
| Operation | 1 byte | Echoed operation |
| Status | 1 byte | `0` healthy, `1` unhealthy, `2` invalid request, `3` rate limited |
| Request-ID length | 1 byte | 0–128 bytes |
| Request ID | variable | Echoed for valid requests |
| API-version length | 1 byte | Length of the UTF-8 API version |
| API version | variable | Current `API_VERSION` |

`health` confirms that the monitor completed a request. `ready` reads the
host-published atomic `MonitorReadiness` state. Applications update that state
outside network workers; a false value produces `unhealthy`. The protocol does
not invoke arbitrary callback code, run an integrity scan, or perform a
database write.

## Rotation and client retries

`MonitorServer::replace_authorized_client_fingerprints` swaps the allowlist
atomically. Operators can add a new certificate fingerprint, update clients,
then remove the old fingerprint. The server reads authorization state for each
request, and connections are single-request. Revocation applies to requests
whose allowlist check happens after the replacement; a request already past
that check may finish in flight. Rotation is not a cancellation or fencing
mechanism for an already-authorized request. `MonitorClient` reconnects for
each request and retries only health/readiness calls, with at most three
attempts and bounded backoff. These operations are read-only and safe to
repeat.

## Explicit limitations

This is a monitoring control plane, not a database gateway. It has no document
data path, SQL endpoint, transaction endpoint, backup endpoint, replication,
or cloud failover. `RequestId` remains correlation metadata; this feature does
not add durable idempotency for database mutations. The engine is still
embedded-first, single-writer, and not encrypted at rest. Certificate
revocation is fingerprint-allowlist based; CRL/OCSP processing is not included.
No power-loss or hardware-level durability guarantee is implied by these
network tests.

## Application integration

Build with `--features mtls-monitor` and configure the server with a PEM server
chain, private key, client CA bundle, and one or more SHA-256 fingerprints of
client leaf certificates. Keep private keys outside source control and container
images, readable only by the service account. `MonitorClientConfig` requires a
server address, expected DNS/IP name, server CA, client chain/key, finite
timeouts, and a retry count from one to three. Test with synthetic certificates
before deploying. The module does not generate production certificates or
modify firewall/container settings.
