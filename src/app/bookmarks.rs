use super::*;

impl App {
    pub(super) fn try_bookmark_key(&mut self, key: KeyEvent) -> bool {
        let Some(bm) = self
            .bookmarks
            .iter()
            .find(|b| {
                b.key
                    .as_deref()
                    .and_then(|k| crate::keys::KeyChord::parse(k).ok())
                    .is_some_and(|chord| chord.matches(&key))
            })
            .cloned()
        else {
            return false;
        };
        self.apply_bookmark(bm);
        true
    }

    pub(super) fn apply_bookmark_named(&mut self, name: &str) -> bool {
        let Some(bm) = self.bookmarks.iter().find(|b| b.name == name).cloned() else {
            return false;
        };
        self.apply_bookmark(bm);
        true
    }

    pub(super) fn apply_bookmark(&mut self, bm: crate::config::Bookmark) {
        if let Some(ctx) = bm.context.clone()
            && ctx != self.cluster.context
        {
            self.switch_context(ctx);
            self.pending_switch = Some(PendingSwitchDestination::Bookmark(Box::new(bm)));
            return;
        }
        self.apply_bookmark_local(bm);
    }

    pub(super) fn apply_bookmark_local(&mut self, bm: crate::config::Bookmark) -> bool {
        if bm.resource.trim().is_empty() {
            self.flash_warn("bookmark has no resource");
            return false;
        }
        let Some(kind) = self.cluster.resolve(bm.resource.trim()) else {
            self.flash_warn(&format!("No resource matches '{}'", bm.resource));
            return false;
        };
        if let Some(error) = crate::filter::parse(bm.filter.as_deref().unwrap_or("")).error() {
            self.flash_warn(&format!("filter: {error}"));
            return false;
        }
        self.flash_err = false;
        if let Some(ns) = &bm.namespace
            && namespace_patterns::is_pattern(&normalize_ns(ns))
        {
            self.resolve_namespace_pattern(
                normalize_ns(ns),
                NamespacePatternAction::Bookmark(Box::new(bm)),
            );
            return true;
        }
        self.finish_bookmark_local(bm, kind);
        true
    }

    pub(super) fn finish_bookmark_local(&mut self, bm: crate::config::Bookmark, kind: Kind) {
        self.flash_err = false;
        self.apply_resolved_resource_query(
            crate::filter::ResourceQuery {
                resource: bm.resource.clone(),
                namespace: bm.namespace.clone(),
                context: None,
                layout: bm.layout.clone(),
                filter: bm.filter.clone().unwrap_or_default(),
            },
            kind,
        );
        if let Some(sort) = &bm.sort {
            self.apply_sort_spec(sort);
        }
        let warning = self.flash_err.then(|| self.flash.clone());
        match bm.view.as_deref() {
            Some("xray") => self.open_xray(),
            Some("pulse") => self.open_pulse(),
            _ => {}
        }
        let opening_error = self.flash_err.then(|| self.flash.clone());
        match (opening_error, warning) {
            (Some(error), Some(warning)) if error != warning => {
                self.flash_warn(&format!("{error} · {warning}"));
            }
            (Some(_), _) => {}
            (None, Some(warning)) => self.flash_warn(&warning),
            (None, None) => {
                self.flash = format!("bookmark: {}", bm.name);
                self.flash_err = false;
            }
        }
    }

    fn apply_sort_spec(&mut self, spec: &str) {
        let (name, desc) = match spec.rsplit_once(':') {
            Some((col, "desc")) => (col.trim(), true),
            Some((col, "asc")) => (col.trim(), false),
            _ => (spec.trim(), false),
        };
        let header = name.to_uppercase();
        self.sort_column = self.display_headers().iter().position(|h| *h == header);
        self.sort_desc = self.sort_column.is_some() && desc;
        if self.sort_column.is_none() {
            self.flash_warn(&format!("bookmark sort column '{header}' not found"));
        }
        self.sort_origin = SortOrigin::Selected { header, desc };
        self.invalidate_rows();
    }
}
