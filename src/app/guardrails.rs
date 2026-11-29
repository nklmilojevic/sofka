use super::*;

/// How much confirmation an action needs, ordered weakest → strongest so the
/// strongest matching guardrail wins.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ConfirmLevel {
    /// Run immediately, no confirmation (an action's default when nothing
    /// forces a prompt).
    #[default]
    None,
    /// The ordinary y/n confirm dialog.
    Plain,
    /// Type the resource name (or the target count for a bulk action).
    TypeName,
    /// Type the current context name.
    TypeContext,
}

impl App {
    /// Evaluate the guardrails matching `action` on `targets` (a `(name, ns)`
    /// list). Returns the confirmation level to require — escalated from
    /// `base` — or `None` when a guardrail blocks the action outright (a
    /// `deny`, or a `max_bulk` the selection exceeds), having flashed why.
    pub(super) fn guard(
        &mut self,
        action: &str,
        plural: &str,
        targets: &[(String, String)],
        base: ConfirmLevel,
    ) -> Option<ConfirmLevel> {
        self.guard_scope(action, plural, targets, base, false)
    }

    pub(super) fn guard_scope(
        &mut self,
        action: &str,
        plural: &str,
        targets: &[(String, String)],
        base: ConfirmLevel,
        all_namespaces: bool,
    ) -> Option<ConfirmLevel> {
        let found = restrictions(
            &self.guardrails,
            &self.cluster.context,
            action,
            plural,
            targets,
            all_namespaces,
        );

        if let Some(reason) = found.deny {
            let tail = if reason.is_empty() {
                String::new()
            } else {
                format!(" — {reason}")
            };
            self.flash_warn(&format!("blocked by guardrail: {action} {plural}{tail}"));
            return None;
        }
        if let Some(max) = found.max_bulk
            && targets.len() > max
        {
            self.flash_warn(&format!(
                "guardrail: {} exceeds the max of {max} for {action} — mark fewer",
                targets.len()
            ));
            return None;
        }
        Some(base.max(found.confirmation))
    }

    /// The `max_bulk` limits matching `action`, checked against the whole
    /// set of `(plural, name, namespace)` targets at once: a limit counts
    /// every target its `resources` and `namespaces` match, whatever kind
    /// each is. Flashes and returns `false` when a limit is exceeded.
    pub(super) fn within_bulk_limits(
        &mut self,
        action: &str,
        targets: &[(String, String, String)],
    ) -> bool {
        if let Some((count, max)) =
            exceeded_bulk_limit(&self.guardrails, &self.cluster.context, action, targets)
        {
            self.flash_warn(&format!(
                "guardrail: {count} exceeds the max of {max} for {action} — select fewer"
            ));
            return false;
        }
        true
    }

    /// Whether a guardrail denies `action` outright, without flashing or
    /// otherwise touching the app. For looking ahead: a caller that is about
    /// to do expensive setup for an action can find out it will be refused
    /// before paying for it. [`Self::guard`] is still the gate — this only
    /// avoids the wasted work.
    pub(super) fn guard_denies(
        &self,
        action: &str,
        plural: &str,
        targets: &[(String, String)],
    ) -> bool {
        restrictions(
            &self.guardrails,
            &self.cluster.context,
            action,
            plural,
            targets,
            false,
        )
        .deny
        .is_some()
    }

    /// Route an about-to-run action through its required confirmation. `Plain`
    /// uses the y/n dialog; the typed levels use a prompt that must match a
    /// resource name (`name_hint`) or the context; `None` runs immediately.
    pub(super) fn begin_guarded(
        &mut self,
        action: ConfirmAction,
        label: String,
        level: ConfirmLevel,
        name_hint: String,
    ) {
        // Full-screen views that launch guarded actions keep their own return
        // target even when a transient overlay (e.g. `?` help) sits above them;
        // every other guarded action starts (and belongs) at the table.
        let host = self.overlay_host_mode();
        self.confirm_return = if matches!(host, Mode::PvcExplore | Mode::Dir | Mode::Argocd) {
            host
        } else {
            Mode::Table
        };
        match level {
            ConfirmLevel::None => self.run_confirm_action(action, self.context_epoch),
            ConfirmLevel::Plain => {
                self.confirm_label = label;
                self.arm_confirm(action);
                self.mode = Mode::Confirm;
            }
            ConfirmLevel::TypeName | ConfirmLevel::TypeContext => {
                let expected = if level == ConfirmLevel::TypeContext {
                    self.cluster.context.clone()
                } else {
                    name_hint
                };
                self.prompt_label = format!("⚠ guardrail — type '{expected}' to confirm:");
                self.prompt_input.clear();
                self.arm_prompt(PromptKind::GuardConfirm {
                    expected,
                    action: Box::new(action),
                });
                self.mode = Mode::Prompt;
            }
        }
    }
}

/// What the matching guardrails restrict, combined: any `deny` blocks, the
/// smallest `max_bulk` applies, and the strongest `confirmation` wins.
#[derive(Debug, Default)]
pub(crate) struct Restrictions {
    pub deny: Option<String>,
    pub max_bulk: Option<usize>,
    pub confirmation: ConfirmLevel,
}

/// Evaluate `[[guardrails]]` for one action without an [`App`], so a bundled
/// adapter can apply the same rules to the set it is really about to act on.
/// A `target = "context"` plugin is guarded before anything knows what it will
/// match, so the runner can only weigh one placeholder target against
/// `max_bulk`; the adapter knows the real count.
pub(crate) fn restrictions(
    guardrails: &[crate::config::Guardrail],
    context: &str,
    action: &str,
    plural: &str,
    targets: &[(String, String)],
    all_namespaces: bool,
) -> Restrictions {
    let mut found = Restrictions::default();
    for g in guardrails {
        if !list_matches(&g.contexts, context)
            || !list_matches(&g.actions, action)
            || !list_matches(&g.resources, plural)
        {
            continue;
        }
        // A namespace filter matches if any target is in a listed namespace.
        if !all_namespaces
            && !g.namespaces.is_empty()
            && !targets
                .iter()
                .any(|(_, ns)| list_matches(&g.namespaces, ns))
        {
            continue;
        }
        if g.deny {
            found.deny = Some(g.reason.clone().unwrap_or_default());
        }
        if let Some(m) = g.max_bulk {
            found.max_bulk = Some(found.max_bulk.map_or(m, |c| c.min(m)));
        }
        if let Some(c) = &g.confirmation {
            found.confirmation = found.confirmation.max(parse_level(c));
        }
    }
    found
}

/// Check every `max_bulk` guardrail matching `context` and `action` against
/// `(plural, name, namespace)` targets, counting only the targets each rule's
/// `resources` and `namespaces` match. Returns `Some((count, max))` for the
/// violated rule with the smallest `max_bulk`, or `None` when every rule allows
/// the selection.
pub(crate) fn exceeded_bulk_limit(
    guardrails: &[crate::config::Guardrail],
    context: &str,
    action: &str,
    targets: &[(String, String, String)],
) -> Option<(usize, usize)> {
    guardrails
        .iter()
        .filter_map(|g| {
            let max = g.max_bulk?;
            if !list_matches(&g.contexts, context) || !list_matches(&g.actions, action) {
                return None;
            }
            let count = targets
                .iter()
                .filter(|(plural, _, ns)| {
                    list_matches(&g.resources, plural)
                        && (g.namespaces.is_empty() || list_matches(&g.namespaces, ns))
                })
                .count();
            (count > max).then_some((count, max))
        })
        .min_by_key(|&(_, max)| max)
}

fn parse_level(s: &str) -> ConfirmLevel {
    match s {
        "type-resource-name" => ConfirmLevel::TypeName,
        "type-context-name" => ConfirmLevel::TypeContext,
        _ => ConfirmLevel::Plain,
    }
}

/// Whether `value` matches any pattern (glob), or the list is empty ("any").
fn list_matches(patterns: &[String], value: &str) -> bool {
    patterns.is_empty() || patterns.iter().any(|p| glob(p, value))
}

/// Minimal glob: `*` matches any run of characters; every other char is
/// literal. Supports the `prod-*`, `*-system`, `*payments*` shapes guardrails
/// use.
fn glob(pattern: &str, value: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == value;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut pos = 0;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            // Leading segment must anchor at the start.
            if !value[pos..].starts_with(part) {
                return false;
            }
            pos += part.len();
        } else if i == parts.len() - 1 {
            // Trailing segment must anchor at the end.
            return value[pos..].ends_with(part);
        } else {
            match value[pos..].find(part) {
                Some(at) => pos += at + part.len(),
                None => return false,
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_shapes() {
        assert!(glob("prod-*", "prod-eu"));
        assert!(!glob("prod-*", "staging-eu"));
        assert!(glob("*-system", "kube-system"));
        assert!(glob("*payments*", "acme-payments-prod"));
        assert!(glob("*", "anything"));
        assert!(glob("exact", "exact"));
        assert!(!glob("exact", "exactly"));
    }

    #[test]
    fn list_matches_treats_empty_as_any() {
        assert!(list_matches(&[], "whatever"));
        assert!(list_matches(&["a".into(), "b*".into()], "bee"));
        assert!(!list_matches(&["a".into(), "b*".into()], "cee"));
    }

    #[test]
    fn parse_level_maps_confirmation_strings() {
        assert_eq!(parse_level("confirm"), ConfirmLevel::Plain);
        assert_eq!(parse_level("type-resource-name"), ConfirmLevel::TypeName);
        assert_eq!(parse_level("type-context-name"), ConfirmLevel::TypeContext);
        assert_eq!(parse_level("bogus"), ConfirmLevel::Plain);
        // Ordering: context is the strongest.
        assert!(ConfirmLevel::TypeContext > ConfirmLevel::TypeName);
        assert!(ConfirmLevel::TypeName > ConfirmLevel::Plain);
    }
}
