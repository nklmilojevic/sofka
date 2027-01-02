# Debugging and incident workflow

## Explain unhealthy (`X`)

A deterministic, evidence-based answer to "why is this broken?" for the selected
object: rollout state, degraded conditions, the blocking pods and their container
failure reasons (ImagePullBackOff, CrashLoopBackOff, OOMKilled, unschedulable,
failed probes), and recent Warning events. No AI, no external service.

`j`/`k` move, `⏎` goes to the resource behind a finding, `E` its events, `l` its
logs, `r` gathers again. A finding you can drill into has a trailing `→`.

Some kinds get their own analysis:

- **Job**: the Failed or Complete condition and its reason, progress, failures
  against `backoffLimit` (container restarts count under
  `restartPolicy: OnFailure`), and failed pods.
- **CronJob**: suspension, schedule, last scheduled and successful runs, runs
  skipped by `concurrencyPolicy: Forbid`, its five newest Jobs (`⏎` opens one),
  and the pods of the latest one.
- **PersistentVolumeClaim**: why it is not bound (a missing class, no default
  class, `WaitForFirstConsumer` with no pod, an unprovisioned volume), pending
  resizes, a ReadWriteOnce claim used on several nodes, and the pods that mount
  it.
- **Node**: Ready state and since when, cordon, taints, pod capacity, and up to
  ten unhealthy pods on the node.
- **Service**: `spec.selector` vs matching pods, ready vs unready EndpointSlices
  (falling back to core `Endpoints`), numeric and named `targetPort` mismatches
  against matching pod container ports, pending `LoadBalancer` addresses,
  `ExternalName` notes, and drillable matching pods.
- **Ingress**: `IngressClass` existence (when cluster-readable), load balancer
  address assignment, backend `Service` existence, exposed ports, and ready
  endpoints, and TLS `Secret` existence, `tls.crt`/`tls.key` presence, and
  X.509 expiry, with drillable findings to classes, services, and secrets.
- **HTTPRoute**: `status.parents` conditions (`Accepted`, `ResolvedRefs`,
  `PartiallyInvalid`), parent `Gateway` existence and `Accepted`/`Programmed`
  state, and backend `Service` existence, ports, and ready endpoints, with
  drillable findings to gateways and services.
- **HorizontalPodAutoscaler**: current vs desired vs min/max replicas (flagging
  workloads pinned at `maxReplicas`), `AbleToScale`, `ScalingActive`, and
  `ScalingLimited` conditions, and `scaleTargetRef` existence with a drillable
  finding to the target workload.
- **PodDisruptionBudget**: `disruptionsAllowed == 0` blocking node drains and
  upgrades, `expectedPods == 0` when the selector matches no pods,
  `currentHealthy < desiredHealthy`, and drillable unhealthy matching pods.
- **Certificate** (`cert-manager.io`): `Ready` and `Issuing` conditions,
  renewal and expiry (`notAfter`), target `Secret` and referenced
  `Issuer`/`ClusterIssuer` health, and the `CertificateRequest` → `Order` →
  `Challenge` issuance chain (when listable), with drillable findings.
- **ExternalSecret** (`external-secrets.io`): `Ready` and `SecretSyncedError`
  conditions, `refreshInterval` and last sync time, referenced
  `SecretStore`/`ClusterSecretStore` health, and target `Secret` status (key
  count only, never values), with drillable findings.

Reading cluster-scoped StorageClasses, IngressClasses, ClusterIssuers, or
ClusterSecretStores needs cluster-scope `list` or `get`. Without RBAC access
(or when a CRD is not in API discovery), referenced objects and lists are
reported as unknown, never as missing or empty.

For Nodes, memory, disk, and PID pressure are warnings when their conditions
are `True`. `NetworkUnavailable=True` is also a warning. These conditions do
not produce warnings when they are `False`. `Unknown` remains a warning, and
the `Ready` condition is assessed separately.

The DaemonSet rollout summary reads available pods from `status.numberAvailable`.

## Timeline (`T`)

A per-object timestamped log of every state change the watch saw this session:
generation bumps, replica and readiness changes, pod phase, restarts, waiting
reasons, condition flips. Diffed from the watch stream, bounded in size, never
written to disk.

Restart history includes normal init containers and native sidecars. It keeps
completed init restart counts in its total, so the end of initialization does
not reset the count. The pod table excludes normal init restarts after
initialization is complete.

## Diff (`:diff`)

`:diff` supports three comparison modes:

- **Single object (`:diff`)**: a unified diff of the live object against its
  `last-applied-configuration`. When that annotation is missing - as it is for
  every Flux-, ArgoCD-, or Helm-managed object, which nothing ever
  `kubectl apply`s - sofka diffs against the previous revision this session's
  watch saw instead, so "what just changed?" has an answer on GitOps clusters.
  The last revision of up to 256 changed objects is kept in memory. Single-object
  diffs support automatic refresh (`r`) and baseline reset (`R`).
- **Two marked rows (`space` + `:diff`)**: mark exactly two visible rows in any
  table and run `:diff` to compare them directly (with `---`/`+++` headers and
  table order). In `helmhistory` (or `:helm`), marking two revisions compares
  their decoded values and rendered manifests directly, ordered from the older
  revision to the newer one. Marking more than two visible rows warns instead of
  guessing. Two-object diffs are static (`○ static`).
- **Cross-context diff (`:diff @<context> [namespace]`)**: compares the selected
  object against its counterpart in another kubeconfig context without changing
  the active context. Context names fuzzy-complete after `@` (with Tab/Shift-Tab
  or Down/Up, matching `:resource @context`). Omit the namespace to use the
  selected object's namespace; pass a concrete namespace to compare across
  namespaces (including another namespace in the same context). Secret data is
  kept in the same base64-encoded YAML form as single-object `:diff`. Cross-context
  diffs fetch asynchronously with a timeout, cancel if you navigate away or
  switch contexts, and render as static diffs (`○ static`).

## Notifications

`:notify` toggles a notification on the selected object. Sophie watches it so you
don't have to: every state change the watch sees (the same transitions the
timeline records - rollout progress, readiness, phase, restarts, waiting reasons,
conditions) flashes in the status line, rings the terminal bell, and fires a
**desktop notification**.

Each notify is its own bounded single-object watch, so it keeps firing while you
browse other views - "tell me when this rollout finishes" and keep working.
`:notify` on the same row turns it off. Switching contexts stops all active
notifications so events from the previous cluster cannot cross contexts.
Everything is session-local.

`:notify <note>` adds a note that says why you are watching, prepended to every
message for that object: `look at this - pod/web: Ready True → False`. The same
text goes to the status line, the terminal, and `$MESSAGE`, so notifier configs
need no change. `:notify <note>` on an object that is already watched replaces
the note and keeps the watch; bare `:notify` still turns it off. Notes longer
than 80 characters are shortened so the change itself always fits.

```toml
[notify]
bell = true # ring the terminal bell
desktop = "osc777" # "osc777" | "osc9" | "both" | "off"
# command = ["notify-send", "sofka", "$MESSAGE"]     # Linux, inside tmux
# command = ["terminal-notifier", "-title", "sofka"] # macOS ($MESSAGE appended)
```

- `osc777` (default) - rxvt-style title+body, the form Ghostty recommends. Also
  kitty, WezTerm, foot, urxvt.
- `osc9` - iTerm2-style body-only, for iTerm2 and Windows Terminal, which speak
  only that.
- `both` and `off` are also valid. Terminals ignore protocols they don't speak.

Inside a **terminal multiplexer**, which swallows escape sequences from its panes,
set `command` to run a local notifier subprocess instead (`$MESSAGE` is
substituted as a whole argument, never through a shell).

In a **herdr** pane no config is needed at all: sofka detects the pane
environment and delivers through `herdr notification show`, so the toast follows
herdr's own `ui.toast` delivery (in-app, outer terminal, or system).

## Log controls

Press `J` to cycle the JSON view: raw, record, and indented JSON. The setting
applies to buffered and new records and stays active for the session. Set
`json_view` in `[logs]` to `raw` (the default), `record`, or `pretty` to choose
the view a session starts with. A per-cluster or per-context override takes
effect when you switch to a context whose value differs; `J` presses are kept
otherwise. Any other value is reported in `:config` and treated as `raw`.

Record view shows each structured log record (zap, slog, logrus, pino) on one row:
time, level, message, then the other fields as `key=value`. It reads the time from
`time`, `ts`, `timestamp`, or `@timestamp`, the level from `level`, `lvl`, or
`severity`, and the message from `msg` or `message`. A `logger` name (zap, logr)
is shown before the message as `logger: message`. Epoch times become RFC 3339.
Fields keep the order the application wrote them, and a `›` separates the
message from them. Nested objects are flattened into dotted keys in their
original order (`object.kind=Lease`), up to four levels deep and 64 nested
fields per record. Deeper or larger objects, empty objects, and arrays stay
compact JSON. A key that contains a dot is quoted when it would read the same as a
flattened path (`"a.b"=1 a.b=2`). Keys with whitespace, `=`, or `"` are
quoted (`"worker count"=1`). Values with control characters, and strings that read as another JSON type
(`"true"`, `"3"`, `"{}"`), are shown as quoted JSON strings, so a record stays on
one row. Records without a level or message field stay raw.

Each part of a record row has its own style: the message is bright, keys, the
time, and the `›` are dim, and the level token takes its level's color. Values
are colored by type: numbers, booleans, `null`, and quoted strings. WARN and
ERROR rows also tint the message, logger, and values in the level's color.
Search highlights matches across a key and its value (`n=3`).

Set `record_time_format` in `[logs]` to a strftime format to shorten record
times, for example `"%b %d %H:%M:%S%.3f"` for `Oct 08 15:00:20.444`. It applies
to RFC 3339 strings and epoch numbers; other time strings stay as written.
`record_time_zone` picks `utc` (the default) or `local`. Without a format, times
keep their RFC 3339 text. An invalid format or zone is reported in `:config` and
the default is used. A reload re-renders buffered records.

Only individual JSON objects and arrays are formatted. Other text stays unchanged.
Source labels and timestamps stay with their record. The `/` filter matches a
record by its original text or by the formatted row shown for it, so both
`"level":50` and `ERROR` find it; a leading `!` hides a record when either
matches. Color codes are ignored when matching. Severity selection uses the
original record. A matching record shows all its formatted rows.
Application copy/save keeps its existing raw output. Terminal selection copies the
displayed text. Configure the key with `json` in `[keys.logs]`.

Formatting accepts records of at most 4 KiB and the JSON parser depth limit.
The buffer has an 8 MiB budget for inspected input and cached output. Records that
exceed these limits stay raw. Results are cached, so redraws do not parse the buffer.
Extra display rows do not change the record count or buffer limit.

In the pod table, use `Space` to mark pods, then press `l` to open their combined
logs. This includes pods from different namespaces. Each line has a
`[namespace/pod:container]` prefix. Only marked pods still present in the filtered
table are included. With no marks, `l` opens logs for the current row.

The set of marked pods is fixed when the view opens. If a new pod with the same
name replaces a marked pod, its stream ends with a `[sofka]` line instead of
following the new pod. sofka confirms the pod before each log request, so RBAC
must allow `get` or `list` on pods; without either, the stream ends with a
`[sofka]` line. Workload and service logs watch the selector instead: a
pod that a rollout or scale-up creates joins the view with a
`[sofka] following new pod` line and is shown from its first line.
Pods that already existed start from the configured tail. A pod whose labels
stop matching the selector leaves the view with a `[sofka]` line. If RBAC
allows listing pods but not watching them, the pods found at open keep
streaming and a `[sofka]` line says new pods are not followed.

A followed stream that ends reconnects from its last line without repeating
it. That covers dropped connections, API server timeouts, and waking the
machine from sleep. sofka reads the pod when a stream ends and adds a
`[sofka]` line when the container restarted, the pod was recreated (read from
its first line), or the stream stops because the pod was deleted or finished.
Reconnects back off up to 15 seconds while a stream returns nothing new. A refused request, such as
missing RBAC, is reported once and not retried.
Lines with timestamps are sorted by time, even when timestamp text is hidden.
Press `t` to show or hide timestamps without clearing the buffer or restarting
the streams. A paused view keeps the same log line or marker in view, within
the scroll limits. Lines with equal timestamps keep their arrival order. Lines
without a valid timestamp use the newest known time for sorting. If no time is
known, sofka uses the arrival time. A source
error includes its prefix, and other streams continue. The existing filter and
buffer controls apply to the combined view. `p` and `L` still use the current row.

The kubelet logs view (`l`) keeps a bounded follow buffer. Tune the initial tail,
the buffer size, and an optional `since` lookback:

```toml
[logs]
tail = 300 # initial lines fetched per stream (kubectl --tail)
buffer = 5000 # max lines kept while following (oldest dropped)
since = "1h" # optional: only logs newer than this, within the tail limit
fullscreen = false # open log views fullscreen (F toggles per session)
json_view = "raw" # raw, record, or pretty: the JSON view a session starts in
record_time_format = "%b %d %H:%M:%S%.3f" # optional: strftime for record view times
record_time_zone = "utc" # utc or local
```

Press `T` to enter a positive duration such as `90s`, `30m`, `24h`, or `2d`.
Enter `tail` to clear the time window and use the configured tail limit.
Press `Esc` or submit an empty prompt to cancel. Invalid input keeps the active
stream. The value applies to the current view only and does not change the
configuration. The replacement stream keeps the selected sources, filter,
wrapping, timestamps, and follow preference. The `0`–`5` shortcuts still work.
Previous-container logs keep their full history, regardless of this value.

The `since` window, custom durations, and `1`–`5` time anchors keep the initial line limit.
A pod stream requests at most `tail` initial lines per container. Workload and
Service streams request at most `min(tail, 100)` initial lines per container.
The time window can reduce this number. Live following continues after these
initial lines. Previous-container logs keep their full history.

In the view, `/` filters with a case-insensitive substring, a `/regex/`, or a
leading `!` to invert (keep lines that don't match). A malformed regex is flagged
instead of hiding everything. `z` clears the on-screen buffer while the live
stream keeps appending. A pod streams every container's logs at once, unless a
`kubectl.kubernetes.io/default-container` annotation names one: then only that
container streams and `a` switches to every container and back. Full keymap:
[Logs view](keys.md#logs-view).

For history that outlives the pod, use
[VictoriaLogs or Grafana Loki](providers.md#log-provider-victorialogs-and-loki).

## Debug containers and pods

When a pod shell fails, sofka keeps the exit status and the last 16 KiB of
captured standard error in a dialog until you dismiss it. After the command
exits, sofka reads available error output before applying a 100 ms deadline to
an idle pipe. It reads at most 1 MiB after exit so a descendant that keeps
writing cannot block the interface. If the runtime reports a
missing `sh`, press `d` to open the debug image prompt for the same target.
The image is shown before creation. No debug container is created until you
accept the prompt and any required guardrail confirmation. Canceling returns
to the original error. Read-only mode and the `debug` guardrail still apply.
Permission errors and connection failures do not trigger this recovery offer.

`:debug` on a **pod** attaches a temporary ephemeral debug container with
`kubectl debug`. sofka prompts for the image (prefilled from `[debug]`). An empty
`command` starts an interactive shell (bash if the image has it, else sh), like
the pod shell. Set `profile` to pass `--profile=<profile>`, for example
`restricted` where pod security admission or an OpenShift SCC rejects the debug
container kubectl's default profile builds. Unset keeps kubectl's default. The
`d` recovery from a failed shell uses the same setting. `d` in the container
picker sets `--target=<container>` so the debug container shares that
container's process namespace. The ephemeral
container stays on the pod until the pod is recreated - Kubernetes can't remove
it, so there's nothing for sofka to clean up.

`:debug` on a **node** starts a privileged diagnostic pod on it
(`kubectl debug node/<node>`, image `node_image` in `node_namespace`, optional
`node_profile`). That pod mounts the host filesystem at `/host` and joins the host
PID, network, and IPC namespaces, so sofka previews exactly that access and makes
you confirm before creating it. sofka records the node debuggers it started this
session and `:debug-clean` deletes them (matched by the `node-debugger-*` name and
the node). kubectl leaves the pod behind after you exit, so clean up when you're
done.

```toml
[debug]
image = "nicolaka/netshoot:latest" # ephemeral (in-pod) debug image
command = ["bash"] # entrypoint; omit for an interactive shell
profile = "restricted" # pod kubectl debug --profile (optional)
node_image = "nicolaka/netshoot:latest" # node debug pod image
node_namespace = "default" # namespace the node debugger lands in
node_profile = "sysadmin" # kubectl debug --profile (optional)
```

Read-only mode and [guardrails](safety.md#guardrails) gate both actions: the
`debug` action for pods, `node-debug` for nodes. Both are recorded in the
[journal](safety.md#action-journal).

## Diagnostic bundles

`:bundle` assembles a redacted incident bundle for the selected object - its YAML,
the owner, the incident explanation, recent events, the session timeline, bounded
recent logs, and a metrics snapshot - into one Markdown document. It's for handing
an incident between application and platform teams. sofka gathers it off-thread
and shows a preview, then `:bundle-save` writes a private file in `save_dir`
(the system temp directory by default).

sofka replaces these values with a placeholder:

- Secret `data` and `stringData` values.
- Annotation values and literal environment values whose keys or names contain
  `token`, `password`, `secret`, `apikey`, `credential`, or a similar credential
  name.
- The `last-applied-configuration` annotation.
- Pod log text that matches known credential patterns.

Log masking uses known patterns and can miss credentials that do not match them.
Check the bundle before you share it. sofka removes `managedFields`. Environment
variables sourced from Secrets are flagged. They contain references, not literal
values. Every bundle has a manifest that lists what it includes and what it
withholds.

```toml
[bundle]
anonymize = false # replace context/cluster identity with placeholders
log_lines = 200 # max recent log lines per pod
max_pods = 3 # cap how many pods contribute logs
```

## Snapshots

`:snapshot` captures the current table view - its columns and visible rows, plus
metadata (context, cluster, namespace, resource, filter, timestamp) - to a file.
An optional argument sets the format: `text` (default, an aligned table with a
header block), `json`, or `yaml`. Files land in
`$XDG_STATE_HOME/sofka/snapshots` (or `~/.local/state/sofka/snapshots`).

`:snapshots` browses saved captures, newest first with their age. `⏎` opens one in
a viewer with a staleness banner (it's a point-in-time capture), `d` deletes the
highlighted file.

This is not the one-frame `--snapshot` CI flag - this is an interactive
capture-and-review workflow.

## Runtime diagnostics

`sofka info`, structured logging, and credential and IP address redaction are
available from sofka 0.24.8. Run `sofka --version` and update older versions
before collecting diagnostics for a bug report.

`:info` shows the version and build, the latest known release, config sources, live context/cluster/API
server and Kubernetes revision, discovery and Metrics API status, watch error
and reconnect counts, API request latency, the logging destination, and the
state/log/snapshot/bundle directories. It also names the active skin and the
plugins and custom views that loaded.

`sofka info` prints the same report headlessly. It connects briefly - discovery
and Metrics API status are the half of the report that is not on disk - and
still prints everything else if the connection fails:

```sh
sofka info              # connect, report, exit
sofka info --offline    # no connection: build, config, logging, directories
```

`:info` reports the running session's watch error and reconnect counts. A
headless report has no session to count, so it opens one watch instead - the
same resource and namespace a launch would - and reports whether it establishes,
how long the initial sync and watch connection took, and how many objects the
initial list returned. A successful list alone does not count as an established
watch. The probe also waits for successful watch response headers. Discovery
working says nothing about whether watches do: a proxy that closes long-lived
connections passes every other check in this report and still leaves the TUI
with an empty table. The probe gives up after 5s, which is itself the answer
when a first view is too slow to be usable.
When RBAC refuses the watch but allows the list, the probe reports
`established: polling every 2s (watch forbidden)` instead of a failure.
`sofka --check` runs the same probe and prints the same lines.

Identifiers, paths, and counts only, never credentials, tokens, decoded Secret
values, or plugin inputs. Values that could carry a credential - an API server
URL with userinfo, an error string echoing a request header - are redacted
before they are printed. Literal IPv4 and IPv6 addresses are also masked in
reports and logs. URL schemes, ports, and paths remain available for diagnosis.
The `:info` screen also masks its header and status line. Hostnames, resource
names, and file paths can still identify your setup; check them before sharing.

### Request latency

Every Kubernetes API request is timed and bucketed by class, so "the cluster
feels slow" becomes a number:

```
API request latency
  CLASS        COUNT  ERRORS       AVG       P50       P90       MAX
  discovery        4       0     182ms     262ms     524ms     341ms
  watch           12       0      41.2ms    65.5ms   131ms     118ms
  read            37       1      12.8ms    16.4ms    32.8ms    91.2ms
```

`watch` is time to response headers - the stream itself stays open for the life
of the view. Percentiles are bucket upper bounds (powers of two), so read them
as "at most"; `AVG` and `MAX` are exact. `ERRORS` includes requests canceled
before response headers (for example by a timeout), transport failures, and 5xx
responses. A 4xx response is not counted as a latency error.

### Structured logging

Off by default. Turn it on for one run with `SOFKA_LOG`, or in config:

```toml
[logging]
level = "info" # off (default) | error | warn | info | debug | trace
# file      = "/tmp/sofka.log"   # default: <state-dir>/logs/sofka.log
max_size_mb = 8 # rotate to <file>.1 past this size
```

```sh
SOFKA_LOG=debug sofka pods    # overrides [logging] level for one run
tail -f ~/.local/state/sofka/logs/sofka.log
```

Each event is one logfmt line:

```
ts=2026-09-06T18:54:31.845Z level=info event=cluster.connected context=prod cluster=eu-1 kinds=214
ts=2026-09-06T18:54:32.001Z level=info event=watch.start kind=pods ns=default generation=1
ts=2026-09-06T18:54:38.774Z level=warn event=watch.error kind=pods error="too old resource version"
```

`info` covers the session shape - startup, connects, watch starts and re-lists.
`debug` adds one line per API request. `warn` and `error` carry watch failures,
failed requests, state-write failures, and background-task panics.

Every value is redacted on the way in - bearer tokens, kubeconfig credentials,
`key=value` pairs whose key looks like a credential, and URL userinfo - so the
log can be attached to a bug report as it is. Writing happens on its own thread
behind a bounded queue: a stalled filesystem drops lines (counted in `:info`)
rather than stalling the UI.

Concurrent sessions can use the same log file. Writer threads use `<file>.lock`
to coordinate writes and rotation. Each writer opens the current file and reads
its size while it holds the lock. Keep the lock file in place while sessions run.

If a kind is missing, check the discovery line first. When sofka cannot read an
API group, it shows a warning at startup:
`warning: API discovery could not read <group>/<version>: <reason>`. `:info`
shows the same warnings under the cluster discovery status. `sofka --check`
also prints the warnings and the number of API groups that sofka did not read.
Sofka cannot skip the core API group. If it cannot read `v1`, the connection
fails with the reason. If aggregated discovery fails, sofka shows the reason
and reads each API group separately.

### Watch connection errors

`watch failed; retrying: ...` means that sofka could not start or read a
Kubernetes watch. Sofka retries with increasing delays. The displayed rows can
be out of date until the watch recovers.

The message clears when the watch recovers. A new connection is enough for a
watch that resumes from its last resource version. A streaming list must finish
its initial data transfer first. If more than one namespace has failed, the
status keeps a remaining failure visible. The error count and last error stay
in `:info` for diagnosis.

If failures continue, run `SOFKA_LOG=debug sofka pods` and open `:info` to find
the log path. A connection error alone does not identify whether the cause is
the network, a proxy, or the API server.

A `403 Forbidden` on the watch while RBAC allows `list` does not leave this
message on screen. The view switches to a list every 2 seconds, served from the
API server cache (`resourceVersion=0`), and the header shows
`polling 2s (watch forbidden)`. If the list is refused too, the watch error
stays and sofka keeps retrying with increasing delays. A list that fails while
the view is polling shows the same message until a later list succeeds.

## TLS session resumption and HTTP 401

Some endpoints, including the AKS endpoints reported in
[issue #479](https://github.com/nklmilojevic/sofka/issues/479), return HTTP 401
on resumed TLS connections when authentication uses a client certificate.
Sofka can show `watch stream failed: ApiError: Unauthorized` at startup or
when you change context. Other requests, including metrics requests, can fail too.

For an affected cluster, disable TLS session resumption for this run:

```sh
sofka --no-tls-resumption --context my-aks
sofka --no-tls-resumption --context my-aks --check
sofka --no-tls-resumption --context my-aks --snapshot -A pods
```

This option is off by default. When selected, it applies to all contexts used
in the run, including fleet queries and the bundled sanitizer. Each new cluster
TLS connection uses a full handshake. Existing connections can still be reused.
Server certificate and hostname checks remain enabled. This option is separate
from `--allow-v1-client-cert` and does not permit v1 certificates by itself.
Full handshakes add work on new connections, including later reconnects.
Disabling resumption also disables the TLS 1.3 key-exchange hint cache.
X25519-only API servers and HTTPS proxies then need an extra HelloRetryRequest
round trip on every fresh connection.

A 401 alone does not identify this problem. Expired or missing credentials can
also cause it. To check session resumption, use OpenSSL with the certificate,
key, and CA for the affected context. Use the API hostname for `HOST`, or its
`tls-server-name` override, and the API address with its port for `ADDR`:

```sh
HOST=api.example.com
ADDR=api.example.com:443
umask 077
printf 'GET /version HTTP/1.1\r\nHost: %s\r\nConnection: close\r\n\r\n' "$HOST" > req.txt
openssl s_client -tls1_3 -connect "$ADDR" -servername "$HOST" \
  -cert tls.crt -key tls.key -CAfile ca.crt \
  -sess_out sess.pem -ign_eof < req.txt
openssl s_client -tls1_3 -connect "$ADDR" -servername "$HOST" \
  -cert tls.crt -key tls.key -CAfile ca.crt \
  -sess_in sess.pem -ign_eof < req.txt
```

Compare `New` or `Reused` with the HTTP status. Full handshakes that return 200
and resumed handshakes that return 401 support this diagnosis. A server can
reject a ticket and use a full handshake, so more than one attempt can be needed.
Keep private keys and session files private. Remove the temporary files after
the check.

Watch errors use increasing retry delays to limit repeated requests. This delay
is always enabled and does not correct an authentication failure.

## X.509 v1 client certificates

Some MicroK8s kubeconfigs contain an X.509 v1 client certificate. The standard
rustls client certificate loader rejects this format. Sofka identifies this
failure as a client certificate error and rejects the connection by default.

To allow this format for one run, pass the explicit flag:

```sh
sofka --allow-v1-client-cert
sofka --allow-v1-client-cert --check
sofka --allow-v1-client-cert --context microk8s
```

The flag applies to context switches, fleet connections, and bundled plugin
adapters in that run. It is not saved to configuration and does not change
kubeconfig. It supports static `client-certificate-data` / `client-key-data`
and `client-certificate` / `client-key` files. It does not support v1
certificates returned by exec credential plugins. Exec plugins with supported
certificates continue to use the standard client path.

Sofka checks that the v1 certificate matches its private key. The flag does not
disable server certificate verification or change TLS versions and ciphers.
Existing kubeconfig trust settings still apply. X.509 v1 is a certificate
format, not TLS 1.0. V1 certificates cannot contain usage restrictions such as
an extended key usage for client authentication. The API server still decides
whether to accept the client certificate.

To check an inline client certificate for the selected context:

```sh
kubectl config view --raw --minify -o jsonpath='{.users[0].user.client-certificate-data}' \
  | openssl base64 -d -A | openssl x509 -noout -text
```

For a certificate file, use `openssl x509 -in client.crt -noout -text`.
`Version: 1 (0x0)` identifies a v1 certificate. To remove the need for the
flag, have the cluster administrator issue a v3 client certificate and update
your kubeconfig. Keep the existing identity and required permissions.

## HTTPS proxy exclusions

If the API server must use a direct connection, include its host name or IP
address in `NO_PROXY` or `no_proxy`. For example:

```sh
NO_PROXY=rke2-server sofka --check
```

The first value with non-whitespace text takes priority: `NO_PROXY`, then
`no_proxy`. Values that contain only whitespace are ignored. Separate
entries with commas. A domain such as `example.com` matches that domain and its
subdomains. A leading dot or `*.` matches subdomains only. Entries can also be IP
addresses, CIDR ranges, or host names and IP addresses with a port. Use brackets
for an IPv6 address with a port, such as `[2001:db8::1]:6443`. A single `*` excludes
all servers. CIDR entries match literal server IP addresses; sofka does not
resolve host names to test these entries.

These exclusions apply to the environment proxy on startup, context changes,
and explicit `[providers.logs]` and `[providers.metrics]` URLs. Servers without
a matching exclusion keep using the proxy. An explicit `proxy-url` in the
selected kubeconfig cluster takes priority over exclusions for API server
traffic.

Empty entries, such as the one a trailing comma leaves, are skipped. sofka
prints a warning and ignores any entry that is not a host name, IP address or
CIDR range, such as `<local>`, and removes it from the environment that kubectl
and exec plugins see.

To test whether the environment proxy causes a connection failure, remove its
settings for one run:

```sh
env -u HTTPS_PROXY -u https_proxy sofka --check
```

## Teleport local Kubernetes proxy certificates

`tsh proxy kube` can serve a CA certificate as its server certificate. Some TLS
clients reject this with `CaUsedAsEndEntity`, even when the kubeconfig trusts
that exact certificate.

Sofka accepts this setup when the server certificate exactly matches a
certificate in the selected kubeconfig's `certificate-authority` file or
`certificate-authority-data`. No extra flag is required. This also applies when
you change contexts or use fleet mode. A pinned leaf certificate (`CA:FALSE`)
is also accepted when its issuing CA is absent. This avoids `UnknownIssuer`
for kubeconfigs that trust the server certificate itself.

Sofka still checks the certificate dates, hostname (including `tls-server-name`),
allowed usage, and TLS signatures. A different certificate with the same key or
subject does not qualify for this exception. Certificates with name constraints
or unsupported critical extensions do not qualify either. Other server
certificates use standard verification. System trust and in-cluster CA file
reloads continue to use the kube client verifier.

The exception also applies to exec credential plugins and `auth-provider`
entries with `name: oidc`. Exec token refresh and client certificate expiry
continue to use kube-rs credential handling. Other `auth-provider` entries keep
the standard client construction path.

The `--allow-v1-client-cert` flag is separate. It controls the format of the
client certificate and is not needed for a Teleport CA server certificate.

## OIDC token refresh

Sofka supports token refresh for kubeconfig `auth-provider` entries with
`name: oidc`. It uses the cached `id-token` while it is valid and attempts to
refresh it near expiry. The provider configuration must include an `id-token`.
Refresh also requires `idp-issuer-url`, `client-id`, `client-secret`, and
`refresh-token`. These requirements come from kube-client 4.2.0.

The identity provider uses a separate HTTPS connection with system trust.
The Kubernetes API server CA exception does not apply to that connection.

## Exec plugins that ask for input

Some exec credential plugins prompt on the terminal. The common case is
`aws eks get-token` with a profile that assumes a role with `mfa_serial`: the
AWS CLI asks for an MFA code when it has no cached role credentials.

Sofka never lets a plugin prompt behind the TUI. Plugins run without a
controlling terminal, so a prompt fails at once instead of hanging.

- **At startup** the terminal is still free. Sofka runs the plugin attached to
  it, you type the code as in a shell, and sofka connects.
- **While running**, a context switch or watch that hits the prompt asks
  whether to run the auth plugin now. `y` suspends the TUI and runs the plugin
  on the terminal. Sofka then restarts the watch, keeping your view, or retries
  the context switch with its destination. `n` keeps the error, which names the
  command to run in another shell. The question comes once per connection, and only
  over the table or the context picker.

The plugin must cache what it obtains, as the AWS CLI does for assumed roles.
Sofka discards the interactive run's output and connects with a normal run
afterwards. Setting `interactiveMode: Never` on the kubeconfig `exec` entry
turns the prompt off. Headless runs (`--check`, `--snapshot`) prompt at
startup only when stdin is a terminal.
