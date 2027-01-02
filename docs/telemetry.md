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
| `JABAR_OTEL_TARGET` | `otlp`, `otel-env`; `sfw` is reserved and fails closed | `otlp` |
| `JABAR_OTEL_ENDPOINT` | `http://` or `https://` base URL; `otlp` only | `http://localhost:4318` |
| `JABAR_OTEL_HEADERS_FILE` | path to a JSON object of request headers; `otlp` only | none |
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

The standard `OTEL_*` variables never turn export on.

## Targets

| Target | Destination from | Use |
| --- | --- | --- |
| `otlp` (default) | `JABAR_OTEL_*` only | a collector chosen for jabar |
| `otel-env` | the standard `OTEL_EXPORTER_OTLP_*` variables | reuse an existing OpenTelemetry environment |
| `sfw` | reserved, fails closed (`workspaces_profile_unavailable`) | a future Salesforce Workspaces profile |

With `otlp`, every `OTEL_EXPORTER_OTLP_*` variable (endpoints, headers,
protocol, compression, timeouts, certificates) and the sampler variables are
ignored, so an OpenTelemetry environment meant for another program cannot
redirect jabar's data.

In every target, `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` are
ignored (the resource is fixed, see below), batch and span-limit variables are
ignored, and `TRACEPARENT`/`TRACESTATE` at process start are ignored: spans
never join an inherited trace. `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` are
ignored too and the exporter connects directly; proxy support is not
implemented yet (a `JABAR_OTEL_PROXY` setting is a planned follow-up).

### `otel-env`

Read only when `JABAR_OTEL_ENABLED=1` and `JABAR_OTEL_TARGET=otel-env`;
`OTEL_SDK_DISABLED=true` still wins. A signal-specific variable
(`OTEL_EXPORTER_OTLP_TRACES_*`, `OTEL_EXPORTER_OTLP_METRICS_*`) overrides the
generic `OTEL_EXPORTER_OTLP_*` one; a blank value counts as unset. Only the
enabled signals' variables are consulted. Anything that cannot be honoured
exactly turns export off with a reason code rather than being ignored.

| Setting | Accepted | Otherwise |
| --- | --- | --- |
| `*_TRACES_ENDPOINT`, `*_METRICS_ENDPOINT` | full URL, used as is | — |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | base URL; `/v1/traces`, `/v1/metrics` appended | `otel_env_endpoint_missing` if neither is set |
| `*_HEADERS` | `key=value,key=value`, values percent-decoded; signal-specific keys override generic ones | `invalid_headers` |
| `*_PROTOCOL` | unset or `http/protobuf` | `unsupported_protocol` (`grpc`, `http/json`, ...) |
| `*_COMPRESSION` | unset or `none` | `unsupported_compression` (including `gzip`) |
| `*_TIMEOUT` | positive milliseconds, clamped to 1500 | `invalid_timeout` |
| `*_CERTIFICATE` | PEM CA file, as `JABAR_OTEL_CA_FILE` | `invalid_ca_file` |
| `*_CLIENT_CERTIFICATE`, `*_CLIENT_KEY` | not supported | `unsupported_client_certificate` |
| `OTEL_TRACES_SAMPLER` | `always_on`, `always_off`, `traceidratio`, `parentbased_traceidratio` with `OTEL_TRACES_SAMPLER_ARG` (default 1) | `invalid_sampler` |

- Endpoints follow the same URL rules as `JABAR_OTEL_ENDPOINT`. There is no
  fallback to `http://localhost:4318` or to `JABAR_OTEL_ENDPOINT`: setting
  `JABAR_OTEL_ENDPOINT` or `JABAR_OTEL_HEADERS_FILE` with `otel-env` is
  `otel_env_conflict`, so a JABAR endpoint never receives OTEL headers or the
  reverse.
- Headers get the same checks as the headers file (names, control characters,
  framing headers rejected, at most 32) and are allowed only when that
  signal's URL is `https://` or loopback `http://`.
- Compression: the SDK's gzip support is not compiled in (it would add
  dependencies) and the transport sends bodies unmodified, so `gzip` is
  refused rather than silently sent uncompressed.
- One trust store serves both signals: different certificates per signal, or
  an OTEL certificate together with `JABAR_OTEL_CA_FILE`, are rejected.
- The sampler is a fallback: an explicitly set `JABAR_OTEL_TRACE_RATIO` wins,
  and then the sampler variables are not read at all. Spans never have a
  parent, so the parent-based sampler behaves as `traceidratio`.

**Salesforce Workspaces:** do not use `otel-env` there yet. The Workspaces
environment points `OTEL_EXPORTER_OTLP_*` at the local sfw-collector, which
forwards to both Honeycomb and Monitoring Cloud, so `otel-env` would send
jabar's data to both with no way to choose. Use `otlp` with an explicit
endpoint, or the `sfw` profile once destination routing ships.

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
`workspaces_profile_unavailable`, `otel_env_endpoint_missing`,
`otel_env_conflict`, `unsupported_protocol`, `unsupported_compression`,
`unsupported_client_certificate`, `invalid_timeout`, `invalid_sampler`,
`invalid_headers` or `exporter_unavailable`. It is `null` when
export is running. Codes never include the rejected value.

## Status

`jabar/status` carries a `telemetry` object:

```json
{
  "compiled": true, "enabled": true, "exportEnabled": true,
  "configurationValid": true, "reason": null,
  "target": "otel-env", "endpointSource": {"traces": "signal", "metrics": "generic"},
  "headersConfigured": true, "protocol": "http/protobuf", "environment": "prod",
  "metricsEnabled": true, "tracesEnabled": true, "traceRatio": 0.05,
  "exporter": {
    "state": "healthy", "exported": 12, "dropped": 0, "failed": 1,
    "lastError": "timeout", "lastErrorAt": 1798771639
  }
}
```

`endpointSource` appears only with `otel-env` and says, per enabled signal,
whether its URL came from the signal-specific or the generic variable; the URL
itself is never reported. `headersConfigured` is a boolean; header names and
values are never reported.

`state` is `disabled`, `starting`, `healthy`, `backoff` or `stopped`.
`exported` and `failed` count export requests, not spans or points. `dropped`
counts spans refused because the queue was full plus requests skipped while
backing off or after the shutdown deadline. `lastError` is one of
`connection_refused` (also used for unreachable and unresolvable hosts),
`timeout`, `tls_error`, `http_429`, `http_4xx` (any other 4xx, typically a
wrong path or rejected credentials), `http_5xx`, `invalid_response`,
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
- Each request has a 1.5 s timeout (or a shorter `otel-env` timeout) and is sent without holding any lock used
  by queries.
- After a failure, regular exports of both signals pause for 30 s, doubling
  to 120 s, with ±20% jitter. Failures of requests already in flight when the
  pause began do not lengthen it. `Retry-After` (in seconds, capped at 120) is honoured.
  There are no retries within a request.
- On exit, pending data gets one final flush bounded by 2 s in total. On
  Linux, Android, macOS, iOS and FreeBSD this includes `SIGTERM` and
  `SIGINT`, after which the process still dies by the signal; a signal that
  arrives while an orderly exit is already flushing waits for that flush
  instead of cutting it short. On other platforms the signals terminate
  without the flush.
