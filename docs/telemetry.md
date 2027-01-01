# OpenTelemetry export

jabar can export query metrics and sampled query spans over OTLP/HTTP
(protobuf). Export is optional twice over: it is a compile-time feature that
release builds leave out, and even a build with the feature sends nothing
unless `JABAR_OTEL_ENABLED` is set.

```sh
cargo build --release --locked -p jabar-server --features otel
```

The default build contains no OpenTelemetry code. The feature build adds the
OpenTelemetry SDK, a blocking HTTP client (ureq) and rustls with the *ring*
provider. It adds no async runtime, gRPC stack or system TLS library.

## Configuration

Configuration is read from the environment once, when the stdio server or the
daemon starts. To change it for a running daemon, run `jabar stop`; the next
client starts a daemon with the new environment.

| Variable | Values | Default |
| --- | --- | --- |
| `JABAR_OTEL_ENABLED` | `1`, `true`, `0`, `false` | off |
| `JABAR_OTEL_TARGET` | `otlp`; `sfw` is reserved and fails closed | `otlp` |
| `JABAR_OTEL_ENDPOINT` | `http://` or `https://` base URL | `http://localhost:4318` |
| `JABAR_OTEL_HEADERS_FILE` | path to a JSON object of request headers | none |
| `JABAR_OTEL_CA_FILE` | path to PEM CA certificates | bundled Mozilla roots |
| `JABAR_OTEL_SIGNALS` | `metrics,traces`, `metrics` or `traces` | `metrics,traces` |
| `JABAR_OTEL_TRACE_RATIO` | number from 0 to 1 | `0.05` |
| `JABAR_OTEL_ENVIRONMENT` | `prod` or `test` | `prod` |
| `JABAR_OTEL_DESTINATION` | reserved; any value is rejected | unset |

Precedence, first match wins:

1. Built without the feature: off (`feature_not_compiled`).
2. `OTEL_SDK_DISABLED=true`: off (`sdk_disabled`).
3. `JABAR_OTEL_ENABLED` unset, empty, `0` or `false`: off (`disabled`). No
   other variable is read and no file is opened.
4. Any invalid setting: off, with a reason code. Startup is never blocked.
5. Otherwise export starts with the values above.

The standard `OTEL_*` variables never turn export on and never change it:
`OTEL_EXPORTER_OTLP_*` endpoints, headers, protocol, compression and timeouts,
`OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`, sampler, batch and span limit
variables, and `TRACEPARENT`/`TRACESTATE` are all ignored. So are
`HTTP(S)_PROXY` and `ALL_PROXY`: the exporter connects directly.

### Endpoint

`/v1/metrics` and `/v1/traces` are appended to the endpoint's path. The
endpoint must not contain credentials, a query or a fragment. Redirects are
not followed. When a headers file is set, the endpoint must be `https://`
unless it is on loopback.

### Headers file

A JSON object of string values, for example
`{"x-honeycomb-team": "..."}`. The file must be a regular file (not a
symlink), owned by the user running jabar, not readable or writable by group
or others (`chmod 600`), at most 16 KiB and at most 32 headers. `Host`,
`Content-Length`, `Content-Type`, `Content-Encoding`, `Transfer-Encoding` and
`Connection` are rejected. Header values never appear in logs or status.

### CA file

PEM certificates, at most 1 MiB. When set, these certificates replace the
built-in roots rather than adding to them.

## Reason codes

`telemetry.reason` in `jabar/status` is one of: `feature_not_compiled`,
`disabled`, `sdk_disabled`, `invalid_enabled`, `invalid_endpoint`,
`invalid_trace_ratio`, `invalid_signals`, `invalid_environment`,
`invalid_ca_file`, `invalid_headers_file`, `unsupported_target`,
`workspaces_profile_unavailable` or `exporter_unavailable`. It is `null` when
export is running. Codes never include the rejected value.

## Status

`jabar/status` carries a `telemetry` object:

```json
{
  "compiled": true, "enabled": true, "exportEnabled": true,
  "configurationValid": true, "reason": null,
  "target": "otlp", "protocol": "http/protobuf", "environment": "prod",
  "metricsEnabled": true, "tracesEnabled": true, "traceRatio": 0.05,
  "exporter": {
    "state": "healthy", "exported": 12, "dropped": 0, "failed": 1,
    "lastError": "timeout", "lastErrorAt": 1798771639
  }
}
```

`state` is `disabled`, `starting`, `healthy`, `backoff` or `stopped`.
`exported` and `failed` count export requests, not spans or points. `dropped`
counts spans refused because the queue was full plus requests skipped while
backing off or after the shutdown deadline. `lastError` is one of
`connection_refused` (also used for unreachable and unresolvable hosts),
`timeout`, `tls_error`, `http_429`, `http_5xx`, `invalid_response`,
`queue_full` or `shutdown_timeout`; `lastErrorAt` is in Unix seconds.

## What is exported

Resource attributes are exactly `service.name=jabar-lsp`, `service.version`
and `deployment.environment.name`. No host, process, user or SDK attributes
are added.

| Signal | Name | Attributes |
| --- | --- | --- |
| Histogram (seconds) | `jabar.query.duration` | `jabar.operation`, `jabar.outcome`, `jabar.outcome.reason`, `jabar.freshness` |
| Span, one per sampled query | the operation | the above plus `jabar.result.count`, `jabar.result.truncated` |

Every attribute value is a fixed code (`definition`, `answered`, `no_match`,
`stale`, ...), a count or a boolean. Spans are root spans with no events or
links; an incoming trace context is ignored.

Never exported: file paths, URIs, workspace names, symbol names, query text,
source code, error messages, environment values, header values and collector
responses. Tests decode the OTLP payloads and check for sentinel values placed
in each of those places.

Backend (native or SCIP) and queue lane are not yet recorded per query and are
therefore not exported.

## Delivery

- Span queue 2048, batches of 256, flushed every 5 s. A full queue drops the
  span and counts it; recording never blocks a query.
- Metrics are cumulative and exported every 60 s.
- Each request has a 1.5 s timeout and is sent without holding any lock used
  by queries.
- After a failure, regular exports pause for 30 s, doubling to 120 s, with
  ±20% jitter. `Retry-After` (in seconds, capped at 120) is honoured.
  There are no retries within a request.
- On exit, including `SIGTERM` and `SIGINT`, pending data gets one final flush
  bounded by 2 s in total.
