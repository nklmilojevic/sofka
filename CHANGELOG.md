# Changelog

## v0.44.1 - 2026-12-09

This release fixes port-forwards that use the wrong cluster after a context switch or credential renewal.

### Fixes

- Port-forwards started after a `:ctx` context switch now use the selected cluster. Before this fix, they failed with pod not found errors.
- Renewed exec credentials now apply to new port-forwards even when no port-forward is active. Before this fix, new port-forwards used expired credentials.

## v0.44.0 - 2026-12-09

This release lets you start sofka with a filter or a saved bookmark. It also fixes plain-text search and filter editing.

### New features

- The CLI has two new launch flags: `--filter EXPR` and `--bookmark NAME`. Scripts and launchers can open a filtered view or a saved bookmark directly.

### Fixes

- Plain-text search no longer matches the AGE, time, or metric columns, so number searches return fewer unrelated rows. The selection now stays on its row while you edit a filter.

## v0.43.0 - 2026-12-08

This release adds opt-in bearer token authentication for log and metrics providers. It also adds port forwards on workloads and fixes proxy support for providers.

### New features

- Set `auth = "kubeconfig"` in `[providers.logs]` or `[providers.metrics]` to send your bearer token to an HTTPS endpoint. This lets OpenShift LokiStack and Thanos Querier routes work for non-admin users.
- You can now press `f` or `F` on deployments, statefulsets, daemonsets, and replicasets. Plugins can also start a port forward on these workloads.

### Fixes

- Log and metrics providers now use `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` for explicit provider URLs. Before this fix, `L` and `:rightsize` ignored these variables and connected directly.

## v0.42.2 - 2026-12-07

This release fixes input after suspend, several search and watch bugs, and a JSON security issue. It adds no new features and changes no settings.

### Fixes

- Fixes keyboard input that stalled after sofka resumed from suspend on macOS and Linux. Input now reaches sofka right away after resume.
- Fixes several bugs in fuzzy search, resource watches, Windows trash cleanup, Argo CD ApplicationSet counts, and journal credential handling.
- Fixes JSON handling that could overflow the stack with crafted input. This closes a security advisory.
- Updates the Kubernetes client library to 5.3.0. Exec and attach sessions no longer hang.

## v0.42.1 - 2026-12-05

This release fixes a blank screen problem. sofka now redraws the full screen when you return from an external editor.

### Fixes

- sofka now redraws the full screen after you exit an external editor. Before, headers and rows could stay blank.

## v0.42.0 - 2026-12-04

This release adds more `Explain` coverage, a Grafana Loki log source, cross-context `:diff`, and a built-in YAML editor. It also adds an optional live preview pane for wide terminals.

### New features

- `Explain` now covers Service, Ingress, HTTPRoute, HorizontalPodAutoscaler, PodDisruptionBudget, cert-manager Certificate, and ExternalSecret. Press Enter on a finding to open its target resource.
- Grafana Loki is a new log provider with `type = "loki"`. Use `L`, `:vlogs`, or `:loki` to read historical and live Loki logs.
- The `:diff` command compares two marked rows directly, including Helm release revisions. Use `:diff @<context> [namespace]` to compare an object with another kubeconfig context.
- Port forwards no longer run `kubectl port-forward`. They reconnect after pod restarts and rollouts, and the local port stays open.
- Edit a resource in a built-in YAML editor that shows a diff before it saves. Also add Deployment rollout pause and resume, node taint changes, and label and annotation changes for many objects at once.
- Add an optional live preview pane next to the table in wide terminals. Turn it on with `:preview`. Set options under `[preview]`.

## v0.41.0 - 2026-11-30

sofka 0.40.0 adds new config locations and safer Argo CD syncs. It also fixes safety checks, panics, redaction gaps, and cluster connection problems.

### New features

- Argo CD refuses a sync when the Application has an operation in progress. The sync no longer replaces the pending operation. The operation shows `sofka` as the initiator.
- sofka reads drop-in config files from `$XDG_DATA_DIRS/sofka/conf.d` and `$XDG_CONFIG_DIRS/sofka/conf.d`. This lets you share config across a system.
- sofka reads read-only plugin packages from `$XDG_DATA_DIRS/sofka/plugins`.
- The `SOFKA_CONFIG_DIR` variable sets the sofka config directory. It does not change `XDG_CONFIG_HOME` for child processes.
- `sofka info` and the `:config` view show the loaded XDG drop-in files.

### Fixes

- Readonly mode and guardrails now apply to more actions. This includes Helm uninstall and rollback, `kubectl edit`, `kubectl attach`, and container shell actions.
- A context switch now cancels open dialogs.
- Force delete checks run again when you toggle force in the delete dialog.
- An invalid config file no longer disables the other config files. Only the invalid file is skipped.
- `:reload` removes aliases that you deleted.
- Table sorting keeps the active column when you switch between all namespaces and one namespace.
- Sorting no longer panics on NaN values.
- The log view no longer panics when you toggle timestamps.
- Exec auth plugins run once for each cluster connection.
- HTTPS proxies no longer receive cluster TLS overrides.
- Provider autodiscovery fails when matching services exist in more than one namespace. Credentials no longer go to autodiscovered services.
- Aggregated API discovery no longer stalls for minutes when a server returns 503.
- Watches recover after HTTP 410 errors.
- Redaction catches PEM private keys, YAML block scalars, JSON-escaped credentials, and CLI credential flags.
- Incident bundles scan more fields for secrets.
- Node drain retries transient errors.
- A suspended command no longer loses keyboard input to sofka.

### Other changes

- The help screen and docs list all keys and palette commands. CI checks this.

## v0.40.0 - 2026-11-27

This release adds actions and selective sync to the Argo CD view. It also fixes a crash in tables with very wide cells.

### New features

- You can now act on the current Application in `:argocd` and sync only some of its resources. Press `space` to mark rows, `t` on row 0 to act on the Application itself, and `s` to start a selective sync.

### Fixes

- Tables with a very wide cell, such as a Service with more than 6,000 ports, no longer crash. Trailing columns such as `AGE` now stay visible, and tables render faster.

## v0.39.0 - 2026-11-25

This release fixes Argo CD syncs that sofka starts. Syncs now use the sync options and retry settings of each Application.

### Fixes

- sofka now sends each Application's sync options and retry settings to Argo CD, so options such as `CreateNamespace=true` take effect. Sync now and Sync with prune now also need `get` permission on Applications.

## v0.38.0 - 2026-11-23

This release adds a searchable API resource browser and child app actions in `:argocd`. It also fixes table scrolling and removes Intel macOS release builds.

### New features

- Adds a searchable API resource browser. Open it with `:api-resources`, `:aliases`, or `Ctrl+A`. The browser lists the resource kinds that the cluster exposes.
- Adds the `t` key in `:argocd`. It opens the action menu on child Applications and ApplicationSets. You do not leave the parent view to run the action.
- Adds the opt-in `[skin] cursor = "tint"` setting. The cursor row keeps its status, badge, and filter colors. The default stays a solid bar.
- Resumes logs autoscroll when you scroll down to the bottom of the logs view.

### Fixes

- Fixes table scrolling when a filter narrows or rows are deleted. Earlier rows return to the view, and no blank space appears below them.

### Other changes

- Removes the `x86_64-darwin` build from the flake and the release cache. Intel Mac users must build `sofka` from source.

## v0.37.0 - 2026-11-16

This release shows your position along long log lines. It also fixes plugin cancellation on NixOS and in Nix build sandboxes.

### New features

- The logs view now shows a horizontal scrollbar for long log lines that do not wrap. You can see where the view sits along a line while you scroll with the arrow keys.

### Fixes

- Cancelling a plugin now stops all processes that the plugin started. Before, the cancel failed on NixOS and in Nix build sandboxes, so some processes kept running.

## v0.36.0 - 2026-11-15

This release gives you a faults filter for Events, built-in Karpenter views, and a suspend action for shell job control. It also fixes template lists on OpenShift.

### New features

- The Events table and the events view (`E`) have a faults filter on `Ctrl+Z`. Only events with a type other than `Normal` stay visible.
- NodePools and NodeClaims now have built-in columns, including CPU and MEMORY usage against each limit. Pressing `enter` on a NodePool now opens its NodeClaims instead of the YAML.
- A new `suspend` action lets you send sofka to the background with shell job control. The action has no default key, so bind it in `[keys.global]` to use it.
- The header now hides its logo when a context name, cluster URL or resource title would be cut off. The logo stays when all the text fits.

### Fixes

- On OpenShift, `templates.template.openshift.io` now lists template objects. The `processedtemplates` entry is removed because it only accepts create.

## v0.35.1 - 2026-11-10

This release fixes the cursor colors in resource tables.

### Fixes

- The cursor row in resource tables uses the solid lavender bar again, so it matches pickers and lists. The `gruvbox-light` skin also gets its previous surface colors back.

## v0.35.0 - 2026-11-10

sofka 0.34.0 adds a context picker key, line copy in logs and documents, and `:config edit`. It also fixes actions that hit the wrong target, lost failure messages, and credential leaks in files and terminal output.

### New features

- Adds a `contexts` table action. It opens the context picker and is unbound by default. Set a key under `[keys.table]` to use it.
- Adds `V` to select a range of lines in logs, YAML, describe, diff, and events. Press `y` to copy the selected lines.
- Adds `:config edit` to open a config file in your editor. sofka reloads the config when the editor closes.
- Adds Terraform support in the Flux views for tofu-controller. Use `t` to reconcile, suspend, or resume a Terraform. The list shows the applied revision and the plan state.
- Keeps the status colors on the cursor row in resource tables. You can read the status of a pod while the cursor is on it.
- Publishes a Sigstore bundle with each release and signs `SHA256SUMS`. The release package guide shows how to verify a download.

### Fixes

- Keeps action menu targets when rows change. Enter acts on the object that the menu opened for. The saved targets clear when the menu closes.
- Keeps the delete confirmation resource kind stable. A namespace lookup no longer changes the view during a delete.
- Shows action failures after a refresh or view change. The status bar no longer hides them.
- Saves bundles as private files. Masks known credential patterns in pod logs and in literal environment values with credential names.
- Passes values in imported k9s shell scripts as arguments. A value can no longer run as a command. sofka warns when a script needs manual changes.
- Quits cleanly on SIGTERM and SIGHUP. The terminal is restored before sofka exits.
- Merges namespace and sort changes from each process. One process no longer erases the changes of another.
- Removes credentials and control characters from text printed to the terminal, such as startup errors and plugin output.
- Keeps the selected pod in the faults view during bursts of watch updates.
- Ends kubectl options before resource and context names. A name that starts with `-` no longer changes the active context.
- Uses the configured drill for Cluster API MachineDeployments when you press Enter. Machines stays the default when no drill is set.
- Opens the default layout when you select a resource that names no layout.
- Resolves HelmRelease `dependsOn` entries as HelmReleases in the GitOps view. Before, they showed as Kustomizations.

### Other changes

- Replaces the `fs2` dependency with standard library file locks. The minimum Rust version is now 1.89.
- Explains that `:events` follows the current namespace. Press `0` to show all namespaces.

## v0.34.0 - 2026-11-01

This release shows Argo CD sync progress and lets you pin table columns. It also fixes proxy login, `NO_PROXY` handling, table watches on Kubernetes 1.37, and filter selection.

### New features

- Shows Argo CD sync progress in the list and the Argo CD view. The SYNC column shows `Syncing`, and the view lists the sync result and the failed objects.
- Lets you choose which columns stay fixed during horizontal scrolling. Set `pin` in a view to list the headers that stay in view.

### Fixes

- Fixes proxy login for user names and passwords with special characters, such as `@`. Before, the proxy rejected these credentials with `407`.
- Fixes `NO_PROXY` handling with entries that the Kubernetes client cannot read, such as a trailing comma. Before, sofka stopped. Now sofka skips the entry, warns, and keeps an explicit kubeconfig `proxy-url`.
- Fixes the table watch on Kubernetes 1.37 clusters. sofka now requests uncompressed watch events.
- Keeps the selected object when the filter changes. The cursor stays on the object, and before, it moved to the first row.

### Other changes

- Changes how sofka builds Kubernetes API calls for namespaced and cluster-scoped kinds. The request URLs stay the same, so users see no change.

## v0.33.0 - 2026-10-29

sofka adds shell completions for the Nix package, Scoop install on Windows, and per-context badges. It also works when RBAC allows list but not watch.

### New features

- The Nix package now installs shell completions for bash, fish, and zsh.
- CPU values of one core or more now show as cores, such as `64` instead of `64000m`. Values below one core stay in millicores.
- Flux views show SUSPENDED next to READY. A suspended object is visible even when the message is long.
- Windows users can install sofka with `scoop install sofka`. The update check suggests the matching Scoop upgrade command.
- Set `[context_badge]` in a context override file to label a context, such as `prod`. The label shows in the header and in the `:ctx` picker.
- sofka works when RBAC allows list but not watch, because views poll with list every 2 seconds. Before, the views stayed empty with a retry error.

### Fixes

- sofka exits with a short error when the `--kubeconfig` file does not exist. Before, it opened a disconnected TUI that you had to quit by hand.

## v0.32.0 - 2026-10-22

This release changes how keys look in status bar and popup hints. It also adds a way to set a HelmRelease chart version and fixes log scrolling.

### New features

- Keys in the status bar and popup footers now appear in bold, in the key color. You can see each key more easily.
- Press `i` on a Flux `HelmRelease` to set `spec.chart.spec.version`. You no longer need to open the editor to change one field.

### Fixes

- Long log lines now scroll sideways with the arrow keys, or with `h` and `l`. You can read the end of a long line without turning on wrap.
- The namespaces header now shows `R resources`. You can find the `R` key in the view itself.

## v0.31.14 - 2026-10-20

This release fixes owner navigation in Shift-J and `:bundle`. A pod owned by a custom resource now opens the correct kind.

### Fixes

- Shift-J and `:bundle` now find the owner of a pod in the correct API group. Before this fix, a custom resource with the same kind name as a built-in kind opened the wrong kind. If the cluster does not serve the owner group, sofka reports the owner as unresolved.
