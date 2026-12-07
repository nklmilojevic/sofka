use super::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ConfirmLevel {
    #[default]
    None,
    Plain,
    TypeName,
    TypeContext,
}

#[derive(Default)]
pub(super) struct GuardPromptOptions {
    pub prompt_prefix: Option<String>,
    pub prompt_separator: &'static str,
    pub scroll_bottom: bool,
    pub return_mode: Option<Mode>,
}

impl App {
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

    pub(super) fn begin_guarded(
        &mut self,
        action: ConfirmAction,
        label: String,
        level: ConfirmLevel,
        name_hint: String,
    ) {
        self.begin_guarded_with(
            action,
            label,
            level,
            name_hint,
            GuardPromptOptions::default(),
        );
    }

    pub(super) fn begin_guarded_with(
        &mut self,
        action: ConfirmAction,
        label: String,
        level: ConfirmLevel,
        name_hint: String,
        options: GuardPromptOptions,
    ) {
        let host = self.overlay_host_mode();
        let default_return = if matches!(host, Mode::PvcExplore | Mode::Dir | Mode::Argocd) {
            host
        } else {
            Mode::Table
        };
        self.confirm_return = default_return;
        match level {
            ConfirmLevel::None => self.run_confirm_action(action, self.context_epoch),
            ConfirmLevel::Plain => {
                if let Some(mode) = options.return_mode {
                    self.confirm_return = mode;
                }
                self.confirm_label = label;
                self.arm_confirm(action);
                self.mode = Mode::Confirm;
            }
            ConfirmLevel::TypeName | ConfirmLevel::TypeContext => {
                if let Some(mode) = options.return_mode {
                    self.confirm_return = mode;
                }
                let expected = if level == ConfirmLevel::TypeContext {
                    self.cluster.context.clone()
                } else {
                    name_hint
                };
                self.prompt_label = format!("⚠ guardrail — type '{expected}' to confirm:");
                if let Some(prefix) = options.prompt_prefix {
                    self.prompt_label =
                        format!("{prefix}{}{}", options.prompt_separator, self.prompt_label);
                }
                if options.scroll_bottom {
                    self.popup_scroll = usize::MAX;
                }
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

#[derive(Debug, Default)]
pub(crate) struct Restrictions {
    pub deny: Option<String>,
    pub max_bulk: Option<usize>,
    pub confirmation: ConfirmLevel,
}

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

fn list_matches(patterns: &[String], value: &str) -> bool {
    patterns.is_empty() || patterns.iter().any(|p| glob(p, value))
}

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
            if !value[pos..].starts_with(part) {
                return false;
            }
            pos += part.len();
        } else if i == parts.len() - 1 {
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
        assert!(ConfirmLevel::TypeContext > ConfirmLevel::TypeName);
        assert!(ConfirmLevel::TypeName > ConfirmLevel::Plain);
    }
}
