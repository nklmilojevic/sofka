# Filtering and selectors

Press `/` to edit the active filter, Enter to keep it, and Esc to clear it.
Ctrl-U clears the input line. Local terms update as you type; selectors take
effect on Enter, which starts a new watch scoped at the Kubernetes API.
Malformed input shows an error and stays open for editing.

Editing or clearing the filter keeps the cursor on the selected object while it
is still listed, and scrolls it into view. Once the filter hides that object,
the cursor moves to the first row. Turning the `Ctrl+Z` faults filter on or off
works the same way. When adding or clearing a selector restarts the watch, the
cursor finds the object again once the new list arrives, unless you moved it
in the meantime.

Plain text is split into words, and every word must match. A word matches
contiguous text, ignoring case, in the namespace, the name, or an individual
displayed column: `istiod` finds `istiod-7c9f` but not `istio-cni-node`.
Plain-text terms skip built-in relative time columns (`AGE`, `UPDATED`,
`LAST-SEEN`, `DURATION`, `LAST-SCHEDULE`), custom `time` columns, server-table
`date` columns, and live metric columns. Use `age<2h` for object creation age,
`cpu>500m` for CPU usage, or `memory>1Gi` for memory usage. A `|` inside a word
lists alternatives, so `istiod|istio-cni-node` shows both. Kubernetes names and
label values cannot contain `|`, so it always means "or". Prefix a word with
`~` for the loose fuzzy match, where `~khc` finds `kube-httpcache-0`.
Structured markers enable these terms:

| Expression                         | Meaning                                            |
| ---------------------------------- | -------------------------------------------------- |
| `auth`                             | Contiguous text match, case-insensitive            |
| `api\|worker`                      | Either text                                        |
| `"api server"`                     | Contiguous text match with spaces                  |
| `~khc`                             | Fuzzy match; smart case                            |
| `/^api/`                           | Regular expression, case-insensitive               |
| `!canary`                          | Exclude text matches                               |
| `label:example100`                 | Label key or value contains text, case-insensitive |
| `label:"example100"`               | Contiguous label text match, case-insensitive      |
| `label:/^example[0-9]+$/`          | Label regex match, case-insensitive                |
| `-l app=api,env=prod`              | Kubernetes label selector                          |
| `-l app in (api, worker)`          | Kubernetes set selector                            |
| `-l 'app notin (worker),env=prod'` | Quoted selector                                    |
| `-f spec.nodeName=node-3`          | Kubernetes field selector                          |
| `status=CrashLoopBackOff`          | Case-insensitive displayed status                  |
| `cpu>500m`                         | CPU usage in millicores                            |
| `memory>1Gi`                       | Memory usage in bytes, with quantity suffixes      |
| `restarts>=5`                      | Numeric column comparison                          |
| `age<2h`                           | Creation age; seconds, minutes, hours, days, weeks |

Comparisons accept `=`, `==`, `!=`, `>`, `>=`, `<`, and `<=`. `mem` aliases
`memory`; `ns` aliases `namespace`. Other comparison keys name displayed columns.
Well-known paths `metadata.name`, `metadata.namespace`, `spec.nodeName`, and
`status.phase` also work without adding those fields as visible columns.
Quote values with spaces, for example `name='api server'`. Durations may combine
units, such as `1d2h`. CPU and memory use the live metrics snapshot and update
when metrics arrive or disappear. Missing values are unknown, so they do not
match typed comparisons, including negated comparisons; unknown is not zero.
Age queries update as time passes without requiring a resource watch event.

`label:<pattern>` searches the object's own `metadata.labels`, including labels
that are not shown in the table. It works for built-in and custom resources.
Each key and each value is tested separately. A match cannot cross a key/value
boundary or combine text from different labels. Names, annotations, and pod
template labels are outside this term's scope.

Label patterns match contiguous text and ignore case, whether or not they are
quoted. `label:api|worker` matches either text. Label patterns cannot be fuzzy,
because a short fuzzy pattern would match nearly every object that carries many
labels. A match is not whole-value equality.
Regex patterns use `/pattern/` and also ignore case.

`!label:canary` keeps objects with no matching key or value. Objects without labels
fail positive label terms and pass their negation. Empty label values remain
valid; `label:/^$/` finds them. Separate AND terms can match different labels.
Use `-l key=value` when an exact key/value relationship is required.

Use the lowercase prefix `label:` with no space before the pattern. The pattern
must not be empty. `"label:example100"` searches ordinary row text for that literal
string. Label terms update locally as you type and when objects change. They use
the current resource, namespace, and API selector scope and do not restart the
watch. `-l test` still selects objects with the exact label key `test`.

Boolean expressions use spaces or `&&` for AND, `||` for OR, and parentheses
for grouping. AND binds more tightly than OR. `!text` excludes a text match;
`!(expression)` negates a group. For example:

```text
(status=Pending || restarts>=5) && !canary
!(status=Running && age<2h)
("auth" || /^web/) && !/canary/
-l app=api (status=Pending || restarts>=5)
(label:api || label:worker) && !label:canary
-l env=prod label:example100 status=Running
```

Selectors scope the API request and must sit outside Boolean groups. To combine
selectors with OR, group the local alternatives as in the last example. A query
such as `-l app=api || worker` is rejected with an explanation because it would
require different API scopes for the alternatives. Repeated selector flags are
joined with commas, preserving Kubernetes AND semantics. Complex selectors with
spaces can be quoted. Boolean groups may nest up to 32 levels.

The title shows `local`, `server`, `server+local`, or `pending ⏎`. Label and field
selectors are sent directly to Kubernetes; field support depends on the resource
and API server. Unsupported selectors produce a watch error. They are never
silently discarded or replaced by an unfiltered download.

Refresh and namespace changes retain the filter. Drill-down keeps the selectors
and combines them with the drill's own scope; local row terms are cleared because
the child has different columns. A selector unsupported by the child API must be
edited or cleared. Esc first clears the child filter, then returns to the parent
with its original filter. Back/forward history restores the root view's filter.

Palette expressions combine resource, namespace, context, and filter:

```text
:pods -n prod --context west /-l app=api status=Running
:pods all /-f spec.nodeName=node-3 cpu>500m
:deployments --namespace prod /!canary
```

Scope options precede `/filter`; everything following the slash uses the row
grammar. Namespace accepts `-n`, `--namespace`, or the existing positional form;
`all` and `*` select all namespaces. Omitted scope options retain the current
scope. When changing context, resource resolution and the first filtered watch
wait for that context to connect. Expressions use the typed scope literally;
the existing `:resource namespace` completion remains available without a filter.
Saved bookmark and workspace filters also scope their first API request.

A valid local query, bookmark, or workspace replaces a pending context switch.
The app ignores the old connection result. An invalid local query keeps the
pending destination.

To launch directly into a filtered view from the command line, pass `--filter`:

```sh
sofka pods -A --filter '!running'
sofka pods -A --filter '-l app=api status!=Running'
```

Invalid `--filter` expressions fail before connecting to the cluster, and `-l`
and `-f` selectors scope the first watch request.
