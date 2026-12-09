use super::*;

const MAX_RECENT_NAMESPACES: usize = 8;

pub const DEFAULT_SORT_LABEL: &str = "default (ns/name)";

impl App {
    pub(super) fn open_namespaces(&mut self) {
        self.mode = Mode::Namespaces;
        self.ns_filter.clear();
        let current = if self.namespace.is_empty() {
            "<all>"
        } else {
            &self.namespace
        };
        let selected = self.filtered_namespaces().iter().position(|n| n == current);
        self.ns_state.select(selected);
        self.spawn_namespace_fetch();
    }

    pub(super) fn spawn_namespace_fetch(&mut self) {
        self.ns_list_request += 1;
        let request = self.ns_list_request;
        let client = self.cluster.client.clone();
        let kind = self.cluster.resolve("namespaces").map(|k| k.ar);
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let Some(ar) = kind else { return };
            let api: Api<DynamicObject> = Api::all_with(client, &ar);
            if let Ok(list) = api.list(&ListParams::default()).await {
                let mut names: Vec<String> = list
                    .items
                    .into_iter()
                    .filter_map(|o| o.metadata.name)
                    .collect();
                names.sort();
                names.insert(0, "<all>".into());
                let _ = tx
                    .send(Msg::Namespaces {
                        generation: genr,
                        request,
                        list: names,
                    })
                    .await;
            }
        });
    }

    pub fn filtered_namespaces(&self) -> Rc<Vec<String>> {
        let known_namespaces = if self.mode == Mode::Namespaces {
            [
                self.namespace.as_str(),
                self.cluster.default_namespace.as_str(),
            ]
        } else {
            ["", ""]
        };
        if let Some(m) = self.picker_memos.borrow().namespaces.as_ref()
            && m.filter == self.ns_filter
            && m.context == self.cluster.context
            && m.ns_list == self.ns_list
            && m.known_namespaces.each_ref().map(String::as_str) == known_namespaces
            && m.favorites == self.namespace_favorites
            && m.recents
                .iter()
                .map(String::as_str)
                .eq(self.recent_namespaces_for_context())
        {
            return Rc::clone(&m.value);
        }

        let mut out = vec!["<all>".to_string()];
        let mut candidates = self.ns_list.clone();
        for ns in known_namespaces {
            if !ns.is_empty() && !candidates.iter().any(|n| n == ns) {
                candidates.push(ns.to_string());
            }
        }
        candidates.sort();
        let rest = candidates.iter().filter(|n| n.as_str() != "<all>");
        if !self.ns_filter.is_empty() {
            let mut scored: Vec<(i64, &String)> = rest
                .filter_map(|n| self.matcher.score(n, &self.ns_filter).map(|s| (s, n)))
                .collect();
            scored.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
            out.extend(scored.into_iter().map(|(_, n)| n.clone()));
            return self.remember_namespaces(out, known_namespaces);
        }

        let available: std::collections::HashSet<&str> = rest.map(String::as_str).collect();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for f in &self.namespace_favorites {
            if !f.is_empty() && seen.insert(f.clone()) {
                out.push(f.clone());
            }
        }
        for r in self.recent_namespaces_for_context() {
            if available.contains(r) && seen.insert(r.to_string()) {
                out.push(r.to_string());
            }
        }
        for n in candidates.iter().filter(|n| n.as_str() != "<all>") {
            if seen.insert(n.clone()) {
                out.push(n.clone());
            }
        }
        self.remember_namespaces(out, known_namespaces)
    }

    fn remember_namespaces(
        &self,
        out: Vec<String>,
        known_namespaces: [&str; 2],
    ) -> Rc<Vec<String>> {
        let value = Rc::new(out);
        self.picker_memos.borrow_mut().namespaces = Some(NamespaceMemo {
            filter: self.ns_filter.clone(),
            context: self.cluster.context.clone(),
            ns_list: self.ns_list.clone(),
            known_namespaces: known_namespaces.map(str::to_string),
            favorites: self.namespace_favorites.clone(),
            recents: self
                .recent_namespaces_for_context()
                .map(str::to_string)
                .collect(),
            value: Rc::clone(&value),
        });
        value
    }

    fn recent_namespaces_for_context(&self) -> impl Iterator<Item = &str> + Clone {
        self.recent_namespaces
            .get(&self.cluster.context)
            .into_iter()
            .flat_map(|dq| dq.iter().map(String::as_str))
    }

    pub fn is_favorite_namespace(&self, n: &str) -> bool {
        self.namespace_favorites.iter().any(|f| f == n)
    }

    pub fn is_recent_namespace(&self, n: &str) -> bool {
        self.recent_namespaces
            .get(&self.cluster.context)
            .is_some_and(|dq| dq.iter().any(|r| r == n))
    }

    pub(super) fn note_recent_namespace(&mut self, ns: &str) {
        let ns = normalize_ns(ns);
        if ns.is_empty() {
            return;
        }
        let dq = self
            .recent_namespaces
            .entry(self.cluster.context.clone())
            .or_default();
        dq.retain(|r| *r != ns);
        dq.push_front(ns);
        while dq.len() > MAX_RECENT_NAMESPACES {
            dq.pop_back();
        }
    }

    pub(super) fn remember_namespace(&mut self) {
        if !self
            .namespace_memory
            .set(&self.cluster.context, &self.namespace)
        {
            return;
        }
        if let Some(path) = self.namespace_memory_path.clone() {
            let result = match &self.state_writer {
                Some(writer) => writer.save_namespace(self.namespace_memory.snapshot(), path),
                None => self.namespace_memory.snapshot().save(&path),
            };
            if let Err(e) = result {
                self.flash_warn(&format!("failed to save namespace state: {e}"));
            }
        }
    }

    pub(super) fn open_sort_picker(&mut self) {
        if self.display_headers().is_empty() {
            self.flash_warn("no columns to sort by");
            return;
        }
        self.sort_picker_filter.clear();
        self.sort_picker_state
            .select(Some(self.sort_column.map_or(0, |i| i + 1)));
        self.mode = Mode::SortPicker;
    }

    pub fn filtered_sort_entries(&self) -> Rc<Vec<String>> {
        let headers = self.display_headers();
        if let Some(m) = self.picker_memos.borrow().sort_entries.as_ref()
            && m.filter == self.sort_picker_filter
            && Rc::ptr_eq(&m.headers, &headers)
        {
            return Rc::clone(&m.value);
        }

        let mut out = vec![DEFAULT_SORT_LABEL.to_string()];
        if self.sort_picker_filter.is_empty() {
            out.extend(headers.iter().cloned());
            return self.remember_sort_entries(headers, out);
        }
        let mut scored: Vec<(i64, String)> = headers
            .iter()
            .filter_map(|h| {
                self.matcher
                    .score(h, &self.sort_picker_filter)
                    .map(|s| (s, h.clone()))
            })
            .collect();
        scored.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        out.extend(scored.into_iter().map(|(_, h)| h));
        self.remember_sort_entries(headers, out)
    }

    fn remember_sort_entries(&self, headers: Rc<[String]>, out: Vec<String>) -> Rc<Vec<String>> {
        let value = Rc::new(out);
        self.picker_memos.borrow_mut().sort_entries = Some(SortEntryMemo {
            filter: self.sort_picker_filter.clone(),
            headers,
            value: Rc::clone(&value),
        });
        value
    }

    pub(super) fn key_sort_picker(&mut self, key: KeyInput) {
        if edit_action(key.action, &mut self.sort_picker_filter) {
            self.select_best_sort_match();
            return;
        }
        let len = self.filtered_sort_entries().len();
        match (key.action, key.code) {
            (Some(Action::Back), _) => {
                if self.sort_picker_filter.is_empty() {
                    self.mode = Mode::Table;
                } else {
                    self.sort_picker_filter.clear();
                    self.select_best_sort_match();
                }
            }
            (Some(Action::Down), _) => list_step(&mut self.sort_picker_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.sort_picker_state, len, false),
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                &mut self.sort_picker_state,
                len,
                a.page_size(self.picker_page_items),
                true,
            ),
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                &mut self.sort_picker_state,
                len,
                a.page_size(self.picker_page_items),
                false,
            ),
            (Some(Action::Accept), _) => {
                if let Some(entry) = self
                    .sort_picker_state
                    .selected()
                    .and_then(|i| self.filtered_sort_entries().get(i).cloned())
                {
                    self.apply_sort_choice(&entry);
                }
            }
            (Some(Action::Backspace), _) => {
                self.sort_picker_filter.pop();
                self.select_best_sort_match();
            }
            (None, KeyCode::Char(c)) if key.is_text() => {
                self.sort_picker_filter.push(c);
                self.select_best_sort_match();
            }
            _ => {}
        }
    }

    fn select_best_sort_match(&mut self) {
        let idx = if self.sort_picker_filter.is_empty() {
            self.sort_column.map_or(0, |i| i + 1)
        } else if self.filtered_sort_entries().len() > 1 {
            1
        } else {
            0
        };
        self.sort_picker_state.select(Some(idx));
    }

    pub(super) fn sort_by_age(&mut self) {
        if !self.display_headers().iter().any(|h| h == "AGE") {
            self.flash_warn("view has no AGE column");
            return;
        }
        self.apply_sort_choice("AGE");
    }

    fn apply_sort_choice(&mut self, entry: &str) {
        self.mode = Mode::Table;
        self.sort_picker_filter.clear();
        if entry == DEFAULT_SORT_LABEL {
            self.reset_sort();
            self.remember_sort();
            self.invalidate_rows();
            self.flash = format!("sort by {DEFAULT_SORT_LABEL}");
            self.flash_err = false;
            return;
        }
        let Some(idx) = self.display_headers().iter().position(|h| h == entry) else {
            return;
        };
        self.sort_desc = self.sort_column == Some(idx) && !self.sort_desc;
        self.sort_column = Some(idx);
        self.invalidate_rows();
        self.remember_sort();
        self.flash = format!(
            "sort by {entry} {}",
            if self.sort_desc {
                "↓ desc"
            } else {
                "↑ asc"
            }
        );
        self.flash_err = false;
    }

    pub(super) fn open_copy_picker(&mut self) {
        let fields = self.selected_row_fields();
        if fields.is_empty() {
            self.flash_warn("no row selected");
            return;
        }
        self.copy_picker_fields = fields;
        self.copy_picker_filter.clear();
        self.copy_picker_state.select(Some(0));
        self.mode = Mode::CopyPicker;
    }

    pub fn filtered_copy_entries(&self) -> Rc<Vec<(String, String)>> {
        if let Some(m) = self.picker_memos.borrow().copy_entries.as_ref()
            && m.filter == self.copy_picker_filter
            && m.fields == self.copy_picker_fields
        {
            return Rc::clone(&m.value);
        }
        if self.copy_picker_filter.is_empty() {
            return self.remember_copy_entries(self.copy_picker_fields.clone());
        }
        let mut scored: Vec<(i64, (String, String))> = self
            .copy_picker_fields
            .iter()
            .filter_map(|(h, v)| {
                self.matcher
                    .score(&format!("{h} {v}"), &self.copy_picker_filter)
                    .map(|s| (s, (h.clone(), v.clone())))
            })
            .collect();
        scored.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.0.cmp(&b.1.0)));
        self.remember_copy_entries(scored.into_iter().map(|(_, e)| e).collect())
    }

    fn remember_copy_entries(&self, out: Vec<(String, String)>) -> Rc<Vec<(String, String)>> {
        let value = Rc::new(out);
        self.picker_memos.borrow_mut().copy_entries = Some(CopyEntryMemo {
            filter: self.copy_picker_filter.clone(),
            fields: self.copy_picker_fields.clone(),
            value: Rc::clone(&value),
        });
        value
    }

    pub(super) fn key_copy_picker(&mut self, key: KeyInput) {
        if edit_action(key.action, &mut self.copy_picker_filter) {
            self.select_best_copy_match();
            return;
        }
        let len = self.filtered_copy_entries().len();
        match (key.action, key.code) {
            (Some(Action::Back), _) => {
                if self.copy_picker_filter.is_empty() {
                    self.mode = Mode::Table;
                } else {
                    self.copy_picker_filter.clear();
                    self.select_best_copy_match();
                }
            }
            (Some(Action::Down), _) => list_step(&mut self.copy_picker_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.copy_picker_state, len, false),
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                &mut self.copy_picker_state,
                len,
                a.page_size(self.picker_page_items),
                true,
            ),
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                &mut self.copy_picker_state,
                len,
                a.page_size(self.picker_page_items),
                false,
            ),
            (Some(Action::Accept), _) => {
                if let Some((header, value)) = self
                    .copy_picker_state
                    .selected()
                    .and_then(|i| self.filtered_copy_entries().get(i).cloned())
                {
                    self.copy_field(&header, value);
                }
            }
            (Some(Action::Backspace), _) => {
                self.copy_picker_filter.pop();
                self.select_best_copy_match();
            }
            (None, KeyCode::Char(c)) if key.is_text() => {
                self.copy_picker_filter.push(c);
                self.select_best_copy_match();
            }
            _ => {}
        }
    }

    fn select_best_copy_match(&mut self) {
        self.copy_picker_state.select(Some(0));
    }

    fn copy_field(&mut self, header: &str, value: String) {
        self.mode = Mode::Table;
        self.copy_picker_filter.clear();
        let mut shown: String = value.chars().take(60).collect();
        if shown.len() < value.len() {
            shown.push('…');
        }
        self.copy_to_clipboard_async(
            value,
            format!("copied {header}: {shown}"),
            "no clipboard target found (pbcopy/xclip/wl-copy/OSC 52)",
        );
    }

    pub(super) fn favorite_namespace(&self, index: usize) -> Option<String> {
        self.namespace_favorites
            .get(index)
            .filter(|n| !n.is_empty())
            .cloned()
    }

    fn namespace_shortcut(&self, key: KeyInput) -> Option<String> {
        match self.keymap.action("table", &key.event())? {
            Action::AllNamespaces => Some("<all>".to_string()),
            action => Action::FAVORITE_NAMESPACES
                .iter()
                .position(|favorite| *favorite == action)
                .and_then(|index| self.favorite_namespace(index)),
        }
    }

    pub(super) fn key_namespaces(&mut self, key: KeyInput) {
        if edit_action(key.action, &mut self.ns_filter) {
            self.select_best_namespace_match();
            return;
        }
        if key.action.is_none()
            && self.ns_filter.is_empty()
            && let Some(namespace) = self.namespace_shortcut(key)
        {
            self.set_namespace(namespace);
            return;
        }
        let len = self.filtered_namespaces().len();
        match (key.action, key.code) {
            (Some(Action::Back), _) => {
                if self.ns_filter.is_empty() {
                    self.mode = Mode::Table;
                } else {
                    self.ns_filter.clear();
                    self.ns_state.select(Some(0));
                }
            }
            (Some(Action::Down), _) => list_step(&mut self.ns_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.ns_state, len, false),
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                &mut self.ns_state,
                len,
                a.page_size(self.picker_page_items),
                true,
            ),
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                &mut self.ns_state,
                len,
                a.page_size(self.picker_page_items),
                false,
            ),
            (Some(Action::Accept), _) => {
                let filtered = self.filtered_namespaces();
                let has_real_match = filtered.iter().any(|n| n != "<all>");
                let chosen = if !self.ns_filter.trim().is_empty() && !has_real_match {
                    Some(self.ns_filter.trim().to_string())
                } else {
                    self.ns_state
                        .selected()
                        .and_then(|i| filtered.get(i).cloned())
                };
                if let Some(ns) = chosen {
                    self.set_namespace(ns);
                }
            }
            (Some(Action::Backspace), _) => {
                self.ns_filter.pop();
                self.select_best_namespace_match();
            }
            (None, KeyCode::Char(c)) if key.is_text() => {
                self.ns_filter.push(c);
                self.select_best_namespace_match();
            }
            _ => {}
        }
    }

    pub(super) fn select_best_namespace_match(&mut self) {
        let idx = if !self.ns_filter.is_empty() && self.filtered_namespaces().len() > 1 {
            1
        } else {
            0
        };
        self.ns_state.select(Some(idx));
    }

    pub(super) fn set_namespace(&mut self, sel: String) {
        if self.ns_resources_active() && self.ns_resources_refuses(&sel) {
            return;
        }
        let normalized = normalize_ns(&sel);
        if namespace_patterns::is_pattern(&normalized) {
            self.resolve_namespace_pattern(normalized, NamespacePatternAction::Select);
            return;
        }
        self.apply_namespace_selection(normalized);
    }

    pub(super) fn apply_namespace_selection(&mut self, sel: String) {
        self.save_history_filter();
        if self.sort_origin == SortOrigin::Configured {
            self.reset_sort();
        }
        let sort_header = (self.sort_origin == SortOrigin::Unset)
            .then(|| {
                self.sort_column
                    .and_then(|i| self.display_headers().get(i).cloned())
            })
            .flatten();
        self.namespace = sel.clone();
        if let Some(header) = sort_header {
            self.sort_column = self.display_headers().iter().position(|h| *h == header);
            self.sort_desc = self.sort_column.is_some() && self.sort_desc;
        }
        self.drop_owner_scope();
        self.note_recent_namespace(&sel);
        self.remember_namespace();
        self.set_flash(format!("namespace: {}", self.namespace_label()));
        self.ns_filter.clear();
        self.mode = Mode::Table;
        self.table_state.select(Some(0));
        self.record_history();
        self.start_watch();
    }

    pub fn start_disconnected(&mut self, error: &str, target: LaunchTarget) {
        let label = if self.cluster.context.is_empty() {
            "cannot connect".to_string()
        } else {
            format!("cannot connect to '{}'", self.cluster.context)
        };
        self.start_context_picker(target);
        self.flash_warn(&format!("{label}: {error} — pick another context"));
    }

    pub fn start_context_picker(&mut self, target: LaunchTarget) {
        self.pending_launch = Some(target);
        self.open_contexts();
    }

    pub(super) fn open_contexts(&mut self) {
        self.ctx_filter.clear();
        self.ctx_filtering = false;
        self.ctx_list.clear();
        self.ctx_badges.clear();
        self.ctx_state.select(None);
        self.mode = Mode::Contexts;
        self.ctx_badge_request += 1;
        let request = self.ctx_badge_request;
        let tx = self.tx.clone();
        let genr = self.generation;
        let config = self.config.clone();
        tokio::spawn(async move {
            match Cluster::list_context_clusters() {
                Ok(contexts) => {
                    let mut list: Vec<String> =
                        contexts.iter().map(|(name, _)| name.clone()).collect();
                    list.sort();
                    let _ = tx
                        .send(Msg::Contexts {
                            generation: genr,
                            list,
                        })
                        .await;
                    send_context_badges(tx, genr, request, config, contexts).await;
                }
                Err(e) => {
                    let _ = tx
                        .send(Msg::Error {
                            generation: genr,
                            error: e,
                        })
                        .await;
                }
            }
        });
    }

    pub(super) fn refresh_context_badges(&mut self) {
        self.ctx_badge_request += 1;
        let request = self.ctx_badge_request;
        let tx = self.tx.clone();
        let genr = self.generation;
        let config = self.config.clone();
        tokio::spawn(async move {
            if let Ok(Ok(contexts)) =
                tokio::task::spawn_blocking(Cluster::list_context_clusters).await
            {
                send_context_badges(tx, genr, request, config, contexts).await;
            }
        });
    }

    pub fn filtered_contexts(&self) -> Rc<Vec<String>> {
        if let Some(m) = self.picker_memos.borrow().contexts.as_ref()
            && m.filter == self.ctx_filter
            && m.ctx_list == self.ctx_list
        {
            return Rc::clone(&m.value);
        }
        if self.ctx_filter.is_empty() {
            return self.remember_contexts(self.ctx_list.clone());
        }
        let mut scored: Vec<(i64, &String)> = self
            .ctx_list
            .iter()
            .filter_map(|c| self.matcher.score(c, &self.ctx_filter).map(|s| (s, c)))
            .collect();
        scored.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        self.remember_contexts(scored.into_iter().map(|(_, c)| c.clone()).collect())
    }

    fn remember_contexts(&self, out: Vec<String>) -> Rc<Vec<String>> {
        let value = Rc::new(out);
        self.picker_memos.borrow_mut().contexts = Some(ContextMemo {
            filter: self.ctx_filter.clone(),
            ctx_list: self.ctx_list.clone(),
            value: Rc::clone(&value),
        });
        value
    }

    pub(super) fn key_contexts(&mut self, key: KeyInput) {
        let len = self.filtered_contexts().len();
        if self.ctx_filtering {
            if edit_action(key.action, &mut self.ctx_filter) {
                self.select_best_context_match();
                return;
            }
            match (key.action, key.code) {
                (Some(Action::Back), _) => {
                    self.ctx_filter.clear();
                    self.ctx_filtering = false;
                    self.select_current_context();
                }
                (Some(Action::Accept), _) => self.switch_selected_context(),
                (Some(Action::Down), _) => list_step(&mut self.ctx_state, len, true),
                (Some(Action::Up), _) => list_step(&mut self.ctx_state, len, false),
                (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                    &mut self.ctx_state,
                    len,
                    a.page_size(self.picker_page_items),
                    true,
                ),
                (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                    &mut self.ctx_state,
                    len,
                    a.page_size(self.picker_page_items),
                    false,
                ),
                (Some(Action::Backspace), _) => {
                    self.ctx_filter.pop();
                    self.select_best_context_match();
                }
                (None, KeyCode::Char(c)) if key.is_text() => {
                    self.ctx_filter.push(c);
                    self.select_best_context_match();
                }
                _ => {}
            }
            return;
        }
        match (key.action, key.code) {
            (Some(Action::Back), _) => {
                if self.ctx_filter.is_empty() {
                    self.mode = Mode::Table;
                } else {
                    self.ctx_filter.clear();
                    self.select_current_context();
                }
            }
            (Some(Action::Filter), _) => self.ctx_filtering = true,
            (Some(Action::Rename), _) => self.open_rename_context(),
            (Some(Action::FleetMark), _) => {
                if let Some(name) = self
                    .ctx_state
                    .selected()
                    .and_then(|i| self.filtered_contexts().get(i).cloned())
                {
                    self.toggle_fleet_context(&name);
                }
            }
            (Some(Action::Down), _) => list_step(&mut self.ctx_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.ctx_state, len, false),
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                &mut self.ctx_state,
                len,
                a.page_size(self.picker_page_items),
                true,
            ),
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                &mut self.ctx_state,
                len,
                a.page_size(self.picker_page_items),
                false,
            ),
            (Some(Action::Accept), _) => self.switch_selected_context(),
            (None, KeyCode::Char(c)) if key.is_text() => {
                self.ctx_filtering = true;
                self.ctx_filter.push(c);
                self.select_best_context_match();
            }
            _ => {}
        }
    }

    fn select_best_context_match(&mut self) {
        let selected = (!self.filtered_contexts().is_empty()).then_some(0);
        self.ctx_state.select(selected);
    }

    fn switch_selected_context(&mut self) {
        if let Some(name) = self
            .ctx_state
            .selected()
            .and_then(|i| self.filtered_contexts().get(i).cloned())
        {
            self.mode = Mode::Table;
            self.ctx_filter.clear();
            self.ctx_filtering = false;
            self.switch_context_inner(name, self.ctx_reload);
        }
    }

    fn select_current_context(&mut self) {
        let idx = self
            .filtered_contexts()
            .iter()
            .position(|c| *c == self.cluster.context)
            .unwrap_or(0);
        self.ctx_state.select(Some(idx));
    }

    fn open_rename_context(&mut self) {
        if self.deny_readonly() {
            return;
        }
        let Some(old) = self
            .ctx_state
            .selected()
            .and_then(|i| self.filtered_contexts().get(i).cloned())
        else {
            return;
        };
        self.prompt_label = format!("Rename context {old} to:");
        self.prompt_input = old.clone();
        self.arm_prompt(PromptKind::RenameContext { old });
        self.mode = Mode::Prompt;
    }

    pub(super) fn rename_context(&mut self, old: String, new: String) {
        if new == old {
            return;
        }
        if self.ctx_list.contains(&new) {
            self.flash_warn(&format!("context '{new}' already exists"));
            return;
        }
        let claim = self.claim_status(format!("renaming {old} → {new}…"));
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let out = tokio::process::Command::new("kubectl")
                .args(["config", "rename-context", "--", &old, &new])
                .output()
                .await;
            let result = match out {
                Ok(o) if o.status.success() => Ok(()),
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(e) => Err(format!("kubectl failed to start: {e}")),
            };
            let _ = tx
                .send(Msg::ContextRenamed {
                    generation: genr,
                    claim,
                    old,
                    new,
                    result,
                })
                .await;
        });
    }

    pub(super) fn switch_context(&mut self, name: String) {
        self.switch_context_inner(name, false);
    }

    pub(super) fn switch_context_inner(&mut self, name: String, reload: bool) {
        if !reload && name == self.cluster.context && self.cluster.connected {
            return;
        }
        if self
            .context_switch_target
            .as_ref()
            .is_some_and(|(generation, target)| *generation == self.generation && target == &name)
        {
            return;
        }
        self.pending_switch = None;
        self.leave_pvc_explore();
        self.cancel_pending_modals();
        self.reset_preview();
        self.bump_generation();
        self.context_switch_target = Some((self.generation, name.clone()));
        self.set_flash(format!("switching to {name}…"));
        self.stash_view_snapshot();
        self.store.clear();
        self.invalidate_rows();
        let tx = self.tx.clone();
        let genr = self.generation;
        let allow_v1_client_cert = self.cluster.allow_v1_client_cert;
        let no_tls_resumption = self.cluster.no_tls_resumption;
        tokio::spawn(async move {
            let result = Cluster::connect_context(&name, allow_v1_client_cert, no_tls_resumption)
                .await
                .map(Box::new)
                .map_err(|e| crate::k8s::ConnectError::from(&e));
            let _ = tx
                .send(Msg::ContextSwitched {
                    generation: genr,
                    name,
                    result,
                })
                .await;
        });
    }

    pub(super) fn apply_context_switch(&mut self, name: String, cluster: Box<Cluster>) {
        self.ctx_reload = false;
        self.resume_pending = None;
        self.reset_credential_renewal();
        let previous_kind = self.kind.clone().filter(|_| self.cluster.connected);
        self.stop_notifications();
        self.stop_all_port_forwards();
        self.context_epoch += 1;
        self.leave_pvc_explore();
        self.cancel_pending_modals();
        self.reset_preview();
        self.pending_rediscovery = None;
        self.last_rediscovery = None;
        self.launched_node_debuggers.clear();
        self.crd_views.clear();
        self.clear_view_cache();
        self.timeline.clear();
        self.bump_generation();

        let resolved = self.config.resolve(&name, &cluster.cluster_name);
        let prefer_context_namespace = resolved.config.prefer_context_namespace;
        let default_namespace = resolved.config.default_namespace.clone();
        let default_resource = resolved.config.default_resource.clone();

        let pending_launch = self.pending_launch.take();
        let launch_namespace = pending_launch
            .as_ref()
            .and_then(LaunchTarget::resolved_namespace);
        self.namespace = crate::nsmem::resolve_namespace(
            launch_namespace,
            prefer_context_namespace,
            cluster.context_namespace.as_deref(),
            self.namespace_memory.get(&cluster.context),
            default_namespace.as_deref(),
            &cluster.default_namespace,
        );
        self.cluster = *cluster;
        self.pf_client = tokio::sync::watch::channel(self.cluster.client.clone()).0;

        let applied = self.apply_config(resolved, ConfigApplyMode::ContextSwitch);

        self.stack.clear();
        self.history.clear();
        self.history_pos = 0;
        self.kind = None;
        self.kind_plural.clear();
        self.workloads = None;
        self.labels = None;
        self.fields = None;
        self.owner = None;
        self.scope_label = None;
        self.filter.clear();
        self.ns_list.clear();
        self.rbac_allowed = None;
        self.last_rbac_ns = None;
        self.flash = format!("context: {name}");
        self.flash_err = false;
        let first_warning = applied.warnings.first().cloned();
        match self.pending_switch.take() {
            Some(PendingSwitchDestination::ArgocdTarget(jump)) => {
                self.open_remote_managed_resource(*jump, &name);
            }
            Some(PendingSwitchDestination::ArgocdReturn(back)) => {
                self.reopen_argocd(*back);
            }
            Some(PendingSwitchDestination::ResourceQuery(mut query)) => {
                query.context = None;
                self.apply_resource_query(query);
            }
            Some(PendingSwitchDestination::Workspace(ws)) => {
                self.start_workspace(ws);
            }
            Some(PendingSwitchDestination::Bookmark(bm)) => {
                self.apply_bookmark_local(*bm);
            }
            None => match pending_launch {
                Some(LaunchTarget::Bookmark(mut bm)) => {
                    bm.context = None;
                    self.apply_bookmark_local(*bm);
                }
                Some(LaunchTarget::Resource {
                    resource: Some(resource),
                    filter,
                    ..
                }) => {
                    self.open_kind_with_filter(&resource, None, filter.unwrap_or_default());
                }
                pending => {
                    let launch_filter = match pending {
                        Some(LaunchTarget::Resource { filter, .. }) => filter.unwrap_or_default(),
                        _ => String::new(),
                    };
                    let retained = previous_kind.as_ref().and_then(|previous| {
                        self.cluster.resolve(&previous.title()).filter(|kind| {
                            kind.ar.group == previous.ar.group
                                && kind.ar.plural == previous.ar.plural
                        })
                    });
                    if let Some(kind) = retained {
                        let title = kind.title();
                        self.set_root_view(kind);
                        self.filter = launch_filter;
                        self.record_history();
                        self.start_watch();
                        self.set_flash(format!("Viewing {title}"));
                    } else {
                        let default = default_resource.as_deref().unwrap_or("pods");
                        if self.can_open_startup_resource(default) {
                            self.open_kind_with_filter(default, None, launch_filter);
                            if let Some(previous) = previous_kind
                                && !self.flash_err
                            {
                                let title = self
                                    .kind
                                    .as_ref()
                                    .map_or_else(|| self.kind_plural.clone(), Kind::title);
                                self.flash_warn(&format!(
                                    "{} is unavailable in {name}; viewing {title}",
                                    previous.title()
                                ));
                            }
                        } else if let Some(kind) = self.cluster.resolve("pods") {
                            let title = kind.title();
                            self.set_root_view(kind);
                            self.filter = launch_filter;
                            self.record_history();
                            self.start_watch();
                            self.set_flash(format!("Viewing {title}"));
                            if let Some(previous) = previous_kind {
                                self.flash_warn(&format!(
                                    "{} is unavailable in {name}; viewing {title}",
                                    previous.title()
                                ));
                            }
                        } else {
                            self.flash_warn(&format!(
                                "No resource matches '{default}' or 'pods' in {name}"
                            ));
                        }
                    }
                }
            },
        }
        if let Some(w) = &first_warning {
            if self.flash_err {
                self.flash_warn(&format!("{}; {w}", self.flash));
            } else {
                self.flash_warn(w);
            }
        }
        self.flash_discovery_warnings();
        self.start_autostart_forwards();
    }
}

async fn send_context_badges(
    tx: tokio::sync::mpsc::Sender<Msg>,
    generation: u64,
    request: u64,
    config: crate::config::ConfigLoader,
    contexts: Vec<(String, String)>,
) {
    if let Ok(badges) = tokio::task::spawn_blocking(move || config.context_badges(&contexts)).await
    {
        let _ = tx
            .send(Msg::ContextBadges {
                generation,
                request,
                badges,
            })
            .await;
    }
}
