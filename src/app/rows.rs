use super::*;

const WIDTH_FULL_SCAN_LIMIT: usize = 512;
const DIRTY_WIDTH_KEY_LIMIT: usize = 32;

fn record_dirty_width_key(slot: &mut Option<Vec<String>>, key: &str) {
    if let Some(keys) = slot {
        if keys.len() < DIRTY_WIDTH_KEY_LIMIT {
            keys.push(key.to_string());
        } else {
            *slot = None;
        }
    }
}

impl App {
    pub(super) fn invalidate_rows(&self) {
        let mut cache = self.rows_cache.borrow_mut();
        cache.dirty = true;
        cache.dirty_width_keys = None;
    }

    pub(super) fn clear_rows_cache(&self) {
        let mut cache = self.rows_cache.borrow_mut();
        cache.dirty = true;
        cache.keys.clear();
        cache.cells.clear();
        cache.column_widths = None;
        cache.dirty_width_keys = None;
        cache.sort_keys.clear();
        cache.helm_latest = None;
    }

    pub(super) fn invalidate_row(&self, key: &str) {
        let mut cache = self.rows_cache.borrow_mut();
        cache.dirty = true;
        cache.cells.remove(key);
        cache.sort_keys.remove(key);
        record_dirty_width_key(&mut cache.dirty_width_keys, key);
    }

    pub(super) fn invalidate_row_contents(&self, key: &str) {
        let mut cache = self.rows_cache.borrow_mut();
        cache.cells.remove(key);
        cache.rows_rev = cache.rows_rev.wrapping_add(1);
        cache.sort_keys.remove(key);
        record_dirty_width_key(&mut cache.dirty_width_keys, key);
        if !self.filter.is_empty()
            || self.faults_filter_active()
            || self.sort_column.is_some()
            || self.owner.is_some()
            || self.kind_plural == "helm"
        {
            cache.dirty = true;
        }
    }

    pub(super) fn parsed_filter(&self) -> Ref<'_, crate::filter::Structured> {
        if self.filter_cache.borrow().raw != self.filter {
            let mut cache = self.filter_cache.borrow_mut();
            cache.raw = self.filter.clone();
            cache.parsed = crate::filter::parse(&self.filter);
        }
        Ref::map(self.filter_cache.borrow(), |c| &c.parsed)
    }

    fn matches_filter_cached(
        &self,
        o: &DynamicObject,
        key: &RowKey,
        parsed: &crate::filter::Structured,
        cells: &mut crate::store::FastMap<RowKey, CellCacheEntry>,
        now: i64,
    ) -> bool {
        if self.faults_filter_active() && !self.row_has_faults(o) {
            return false;
        }
        if self.filter.is_empty() {
            return true;
        }
        self.eval_filter(o, key, parsed, cells, now)
    }

    pub fn faults_filter_active(&self) -> bool {
        self.faults_only && self.faults_supported()
    }

    fn native_kind(&self) -> Option<&crate::k8s::Kind> {
        self.kind
            .as_ref()
            .filter(|kind| kind.ar.plural.eq_ignore_ascii_case(&self.kind_plural))
    }

    pub(super) fn faults_supported(&self) -> bool {
        self.workloads_active()
            || self.native_kind().is_some_and(|kind| {
                (kind.ar.group.is_empty() && kind.ar.plural == "pods")
                    || crate::columns::has_faults_rule(&kind.ar.group, &kind.ar.plural)
            })
    }

    fn row_has_faults(&self, o: &DynamicObject) -> bool {
        let (group, plural) = if self.workloads_active() {
            match workloads::group_plural(o) {
                Some(kind) => kind,
                None => return true,
            }
        } else {
            match &self.kind {
                Some(kind) => (kind.ar.group.as_str(), kind.ar.plural.as_str()),
                None => return true,
            }
        };
        if group.is_empty() && plural == "pods" {
            pod_has_faults(o)
        } else {
            crate::columns::object_faulted(group, plural, o).unwrap_or(true)
        }
    }

    fn eval_filter(
        &self,
        o: &DynamicObject,
        key: &RowKey,
        parsed: &crate::filter::Structured,
        cells: &mut crate::store::FastMap<RowKey, CellCacheEntry>,
        now: i64,
    ) -> bool {
        parsed
            .terms
            .iter()
            .all(|t| self.eval_term(o, key, t, cells, now) == Some(true))
    }

    fn eval_term(
        &self,
        o: &DynamicObject,
        key: &RowKey,
        term: &crate::filter::Term,
        cells: &mut crate::store::FastMap<RowKey, CellCacheEntry>,
        now: i64,
    ) -> Option<bool> {
        use crate::filter::Term;
        match term {
            Term::Text { negate, pat } => {
                Some(negate ^ self.pattern_match_row(o, pat, key, cells, now))
            }
            Term::Label { negate, pat } => Some(
                negate
                    ^ o.metadata.labels.as_ref().is_some_and(|labels| {
                        labels.iter().any(|(key, value)| {
                            self.pattern_matches(pat, key) || self.pattern_matches(pat, value)
                        })
                    }),
            ),
            Term::Cmp(cmp) => self.eval_cmp(o, key, cmp, cells, now),
            Term::All(terms) | Term::Not(terms) | Term::Any(terms) => {
                let any = matches!(term, Term::Any(_));
                let inverse = matches!(term, Term::Not(_));
                let mut result = Some(!any);
                for t in terms {
                    match self.eval_term(o, key, t, cells, now) {
                        Some(value) if value == any => return Some(value ^ inverse),
                        None => result = None,
                        _ => {}
                    }
                }
                result.map(|v| v ^ inverse)
            }
        }
    }

    fn pattern_match_row(
        &self,
        o: &DynamicObject,
        pat: &crate::filter::Pattern,
        key: &RowKey,
        cells: &mut crate::store::FastMap<RowKey, CellCacheEntry>,
        now: i64,
    ) -> bool {
        let pat_mask = match pat {
            crate::filter::Pattern::Fuzzy(t) if t.is_ascii() => subseq_mask(t),
            _ => 0,
        };
        {
            let mut hay = self.hay_buf.borrow_mut();
            self.write_fuzzy_hay(o, &mut hay);
            if subseq_mask(&hay) & pat_mask == pat_mask && self.pattern_matches(pat, &hay) {
                return true;
            }
        }
        let entry = self.cell_entry(key, o, cells, now);
        if entry.row_mask & pat_mask != pat_mask {
            return false;
        }
        entry
            .cells
            .iter()
            .zip(&entry.cell_masks)
            .enumerate()
            .any(|(i, (c, &m))| {
                self.spec.is_text_searchable_at(i)
                    && m & pat_mask == pat_mask
                    && self.pattern_matches(pat, c)
            })
    }

    fn pattern_matches(&self, pat: &crate::filter::Pattern, text: &str) -> bool {
        use crate::filter::Pattern;
        match pat {
            Pattern::Fuzzy(needle) => self.matcher.score(text, needle).is_some(),
            Pattern::Literal(lit) => lit.matches(text),
            Pattern::Regex(re) => re.is_match(text),
        }
    }

    fn cell_entry<'c>(
        &self,
        key: &RowKey,
        o: &DynamicObject,
        cells: &'c mut crate::store::FastMap<RowKey, CellCacheEntry>,
        now: i64,
    ) -> &'c CellCacheEntry {
        use std::collections::hash_map::Entry;
        let rv = o.metadata.resource_version.as_deref();
        let rollout_current = (self.kind_plural == crate::rollout::VIEW)
            .then(|| self.rollout_current())
            .flatten();
        let fresh = |e: &CellCacheEntry| {
            e.plural == self.kind_plural
                && e.resource_version.as_deref() == rv
                && e.rollout_current == rollout_current
        };
        let slot = match cells.entry(key.clone()) {
            Entry::Occupied(e) if fresh(e.get()) => return e.into_mut(),
            slot => slot,
        };
        let (mut rendered, status_idx, helm_updated) =
            self.spec
                .cells_with_helm_time(o, now, self.server_table.cells(o));
        if self.kind_plural == crate::rollout::VIEW
            && let Some(cell) = status_idx.and_then(|i| rendered.get_mut(i))
        {
            *cell = crate::rollout::status(o, rollout_current).into();
        }
        let cell_masks: Vec<u64> = rendered
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if self.spec.is_text_searchable_at(i) {
                    subseq_mask(c)
                } else {
                    0
                }
            })
            .collect();
        let row_mask = cell_masks.iter().fold(0u64, |a, m| a | m);
        let built = CellCacheEntry {
            plural: self.kind_plural.clone(),
            resource_version: o.metadata.resource_version.clone(),
            cells: rendered,
            status_idx,
            helm_updated,
            rollout_current,
            cell_masks,
            row_mask,
        };
        match slot {
            Entry::Occupied(mut e) => {
                e.insert(built);
                e.into_mut()
            }
            Entry::Vacant(e) => e.insert(built),
        }
    }

    fn write_fuzzy_hay(&self, o: &DynamicObject, out: &mut String) {
        let name = if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            crate::helm::release_name(o).unwrap_or_default()
        } else {
            o.metadata.name.as_deref().unwrap_or("")
        };
        out.clear();
        out.push_str(o.metadata.namespace.as_deref().unwrap_or(""));
        out.push(' ');
        out.push_str(name);
    }

    fn eval_cmp(
        &self,
        o: &DynamicObject,
        key: &RowKey,
        cmp: &crate::filter::Cmp,
        cells: &mut crate::store::FastMap<RowKey, CellCacheEntry>,
        now: i64,
    ) -> Option<bool> {
        use crate::filter::CmpValue;
        if let Some(column) = self.spec.formatted_quantity_column(&cmp.key) {
            let wanted = match &cmp.value {
                CmpValue::Num(value) | CmpValue::Quantity { value, .. } => Some(*value),
                CmpValue::Cpu { quantity, .. } | CmpValue::Mem { quantity, .. } => Some(*quantity),
                _ => None,
            };
            if let Some(wanted) = wanted {
                let actual = crate::views::formatted_quantity_value(o, column)?;
                return wanted
                    .is_finite()
                    .then_some(cmp.op.eval(actual.partial_cmp(&wanted)?));
            }
        }
        if let Some(metric) = self.spec.metric(&cmp.key) {
            let actual = self.metric_value(o, metric)? as f64;
            let wanted = match &cmp.value {
                CmpValue::Cpu { milli: v, .. } | CmpValue::Mem { bytes: v, .. } => *v as f64,
                CmpValue::Num(v) | CmpValue::Quantity { value: v, .. } => {
                    if metric.cpu() && !metric.percentage() {
                        v * 1000.0
                    } else {
                        *v
                    }
                }
                CmpValue::Str(v) if metric.percentage() => v.strip_suffix('%')?.parse().ok()?,
                _ => return None,
            };
            return wanted
                .is_finite()
                .then(|| cmp.op.eval(actual.total_cmp(&wanted)));
        }
        if let Some((index, column)) = self.spec.server_column(&cmp.key) {
            let value = self.server_table.cells(o)?.get(index)?;
            if value.is_null() {
                return None;
            }
            let ordering = match &cmp.value {
                CmpValue::Num(want) if column.numeric() => value.as_f64()?.total_cmp(want),
                CmpValue::Str(want) | CmpValue::Quantity { text: want, .. } => {
                    crate::filter::cmp_folded_lower(&crate::server_table::render(Some(value)), want)
                }
                _ => return None,
            };
            return Some(cmp.op.eval(ordering));
        }
        let ordering = match &cmp.value {
            CmpValue::Cpu { milli: want, .. } => self.row_metrics(o, key)?.0.cmp(want),
            CmpValue::Mem { bytes: want, .. } => self.row_metrics(o, key)?.1.cmp(want),
            CmpValue::Duration(want) => crate::columns::age_secs(o, now)?.cmp(want),
            CmpValue::Quantity { text, .. } => {
                let cell = self.column_cell(o, key, &cmp.key, cells, now)?;
                crate::filter::cmp_folded_lower(&cell, text)
            }
            CmpValue::Num(want) => {
                let cell = self.column_cell(o, key, &cmp.key, cells, now)?;
                crate::filter::cell_number(&cell)?.total_cmp(want)
            }
            CmpValue::Str(want) => {
                let cell = self.column_cell(o, key, &cmp.key, cells, now)?;
                crate::filter::cmp_folded_lower(&cell, want)
            }
        };
        Some(cmp.op.eval(ordering))
    }

    fn row_metrics(&self, o: &DynamicObject, key: &RowKey) -> Option<(i64, i64)> {
        let metric_key = match self.kind_plural.as_str() {
            "pods" => key.as_ref(),
            "nodes" => o.metadata.name.as_deref()?,
            _ => return None,
        };
        self.metrics.get(metric_key).copied()
    }

    fn column_cell<'c>(
        &self,
        o: &'c DynamicObject,
        row: &RowKey,
        key: &str,
        cells: &'c mut crate::store::FastMap<RowKey, CellCacheEntry>,
        now: i64,
    ) -> Option<Cow<'c, str>> {
        if matches!(key, "namespace" | "ns") {
            return Some(o.metadata.namespace.as_deref().unwrap_or("").into());
        }
        let header = self.spec.header_index(key);
        if header.is_none() {
            match key {
                "metadata.namespace" => {
                    return Some(o.metadata.namespace.as_deref().unwrap_or("").into());
                }
                "metadata.name" => return o.metadata.name.as_deref().map(Cow::Borrowed),
                "spec.nodename" => {
                    return o
                        .data
                        .pointer("/spec/nodeName")
                        .and_then(|v| v.as_str())
                        .map(Cow::Borrowed);
                }
                "status.phase" => {
                    return o
                        .data
                        .pointer("/status/phase")
                        .and_then(|v| v.as_str())
                        .map(Cow::Borrowed);
                }
                _ => {}
            }
        }
        if let Some(i) = header {
            if let Some(value) = self.live_cell(o, i) {
                return Some(Cow::Owned(value));
            }
            if let Some(cell) = self.spec.volatile(o, &self.kind_plural, i, now) {
                return Some(Cow::Owned(cell));
            }
            return Some(Cow::Borrowed(
                self.cell_entry(row, o, cells, now).cells.get(i)?.as_str(),
            ));
        }
        if key == "status" {
            let phase = phase(o);
            return (!phase.is_empty()).then_some(Cow::Owned(phase));
        }
        None
    }

    pub fn filter_server_side(&self) -> bool {
        self.applied_filter_labels.is_some() || self.applied_filter_fields.is_some()
    }

    pub fn filter_location(&self) -> &'static str {
        if self.filter_selectors_pending() {
            return " ·pending ⏎";
        }
        if !self.filter_server_side() {
            return " ·local";
        }
        if self.parsed_filter().terms.is_empty() {
            " ·server"
        } else {
            " ·server+local"
        }
    }

    pub fn filter_error(&self) -> Option<String> {
        let parsed = self.parsed_filter();
        if let Some(error) = parsed.error() {
            return Some(error.to_string());
        }
        if self.api_resources_active() && (parsed.labels().is_some() || parsed.fields().is_some()) {
            return Some(api_resources::SELECTOR_WARNING.to_string());
        }
        None
    }

    pub fn filter_selectors_pending(&self) -> bool {
        let parsed = self.parsed_filter();
        parsed.labels() != self.applied_filter_labels.as_deref()
            || parsed.fields() != self.applied_filter_fields.as_deref()
    }

    pub fn filter_highlights(&self) -> bool {
        !self.filter.is_empty() && self.parsed_filter().highlight_pattern().is_some()
    }

    pub fn filter_match_indices(&self, text: &str) -> Option<Rc<[usize]>> {
        if self.filter.is_empty() {
            return None;
        }
        let parsed = self.parsed_filter();
        let pat = parsed.highlight_pattern()?;

        let mut cache = self.highlight_cache.borrow_mut();
        if cache.filter != self.filter {
            cache.filter.clear();
            cache.filter.push_str(&self.filter);
            cache.rows.clear();
        }
        if let Some(hit) = cache.rows.get(text) {
            return hit.clone();
        }
        if cache.rows.len() >= HIGHLIGHT_CACHE_LIMIT {
            cache.rows.clear();
        }
        let idx = self.match_positions(pat, text).map(Rc::from);
        cache.rows.insert(Box::from(text), idx.clone());
        idx
    }

    fn match_positions(&self, pat: &crate::filter::Pattern, name: &str) -> Option<Vec<usize>> {
        use crate::filter::Pattern;
        match pat {
            Pattern::Fuzzy(needle) => self.matcher.indices(name, needle),
            Pattern::Literal(lit) => lit.match_span(name).map(Iterator::collect),
            Pattern::Regex(re) => re.find(name).map(|m| {
                let start = name[..m.start()].chars().count();
                (start..start + m.as_str().chars().count()).collect()
            }),
        }
    }

    pub(super) fn ensure_rows_cache(&self) {
        let mut cache = self.rows_cache.borrow_mut();
        let now = crate::columns::now_secs();
        if !cache.dirty && (!cache.time_sensitive || cache.filter_second == now) {
            return;
        }
        let parsed = self.parsed_filter();
        let headers = self.display_headers();
        let sort_header = self
            .sort_column
            .and_then(|i| headers.get(i).map(String::as_str));
        let time_dependent_sort =
            sort_header.is_some_and(|h| self.spec.is_time_sort(h, &self.kind_plural));
        cache.time_sensitive =
            parsed.terms.iter().any(crate::filter::Term::time_sensitive) || time_dependent_sort;
        cache.filter_second = now;
        cache.rows_rev = cache.rows_rev.wrapping_add(1);

        let volatile_sort = sort_header.is_some_and(|h| self.spec.metric(h).is_some())
            || time_dependent_sort
            || self.kind_plural == crate::rollout::VIEW;
        if self.kind_plural == "helm" {
            let version = self.store.version();
            if cache
                .helm_latest
                .as_ref()
                .is_none_or(|(v, _)| *v != version)
            {
                cache.helm_latest = Some((version, self.helm_latest_revision_keys()));
            }
        } else if cache.helm_latest.is_some() {
            cache.helm_latest = None;
        }
        let RowsCache {
            cells,
            sort_keys,
            helm_latest,
            ..
        } = &mut *cache;
        let helm_latest = helm_latest.as_ref().map(|(_, keys)| keys);

        let empty_sort: Rc<str> = Rc::from("");
        let mut entries: Vec<(SortKey, (&str, &str), &RowKey)> =
            Vec::with_capacity(self.store.len());
        for (k, o) in self.store.iter() {
            if let Some(keep) = helm_latest
                && !keep.contains(k)
            {
                continue;
            }
            if !self.in_owner_scope(o) || !self.workload_row_visible(o) {
                continue;
            }
            if !self.matches_filter_cached(o, k, &parsed, cells, now) {
                continue;
            }
            let primary = match sort_header {
                None => SortKey::Text(empty_sort.clone()),
                Some(h) if volatile_sort => self.column_sort_key(o, h, now),
                Some(h) => {
                    let rv = o.metadata.resource_version.as_deref();
                    match sort_keys.get(k) {
                        Some(e) if e.header == h && e.resource_version.as_deref() == rv => {
                            e.key.clone()
                        }
                        _ => {
                            let key = self.column_sort_key(o, h, now);
                            sort_keys.insert(
                                k.clone(),
                                SortKeyEntry {
                                    header: h.to_string(),
                                    resource_version: o.metadata.resource_version.clone(),
                                    key: key.clone(),
                                },
                            );
                            key
                        }
                    }
                }
            };
            let tie = (
                o.metadata.namespace.as_deref().unwrap_or(""),
                o.metadata.name.as_deref().unwrap_or(""),
            );
            entries.push((primary, tie, k));
        }
        let desc = self.sort_desc && sort_header.is_some();
        entries.sort_unstable_by(|a, b| {
            let mut ord = a.0.cmp_to(&b.0);
            if desc {
                ord = ord.reverse();
            }
            ord.then_with(|| {
                natural_cmp(a.1.0, b.1.0)
                    .then_with(|| natural_cmp(a.1.1, b.1.1))
                    .then_with(|| a.2.cmp(b.2))
            })
        });
        cache.keys = entries.into_iter().map(|(_, _, k)| k.clone()).collect();
        cache.dirty = false;

        let bound = self.store.len().saturating_mul(2).max(64);
        if cache.cells.len() > bound {
            cache
                .cells
                .retain(|k, _| self.store.get(k.as_ref()).is_some());
        }
        if cache.sort_keys.len() > bound {
            cache
                .sort_keys
                .retain(|k, _| self.store.get(k.as_ref()).is_some());
        }
        if cache.cells.capacity() > bound.saturating_mul(4) {
            cache.cells.shrink_to(bound);
        }
        if cache.sort_keys.capacity() > bound.saturating_mul(4) {
            cache.sort_keys.shrink_to(bound);
        }
    }

    fn helm_latest_revision_keys(&self) -> crate::store::FastSet<RowKey> {
        let mut latest: crate::store::FastMap<(String, String), (i64, RowKey)> =
            crate::store::FastMap::default();
        for (k, o) in self.store.iter() {
            let Some(name) = crate::helm::release_name(o) else {
                continue;
            };
            let ns = o.metadata.namespace.clone().unwrap_or_default();
            let ver = crate::helm::revision(o).unwrap_or(0);
            let key = (ns, name.to_string());
            let better = latest.get(&key).is_none_or(|(v, _)| ver > *v);
            if better {
                latest.insert(key, (ver, k.clone()));
            }
        }
        latest.into_values().map(|(_, k)| k).collect()
    }

    pub fn row_count(&self) -> usize {
        self.ensure_rows_cache();
        self.rows_cache.borrow().keys.len()
    }

    pub fn rows(&self) -> Vec<&DynamicObject> {
        self.ensure_rows_cache();
        self.rows_cache
            .borrow()
            .keys
            .iter()
            .filter_map(|k| self.store.get(k.as_ref()))
            .collect()
    }

    pub fn rows_window(&self, offset: usize, n: usize) -> Vec<&DynamicObject> {
        self.ensure_rows_cache();
        self.rows_cache
            .borrow()
            .keys
            .iter()
            .skip(offset)
            .take(n)
            .filter_map(|k| self.store.get(k.as_ref()))
            .collect()
    }

    pub(crate) fn table_column_widths(&self) -> Vec<u16> {
        let offset = self.table_state.offset();
        let window = if self.table_page_rows > 0 {
            self.table_page_rows
        } else {
            64
        };
        self.table_column_widths_window(offset, window)
    }

    pub(crate) fn table_column_widths_window(
        &self,
        offset: usize,
        visible_rows: usize,
    ) -> Vec<u16> {
        use unicode_width::UnicodeWidthStr;

        self.ensure_rows_cache();
        let headers = self.display_headers();
        let faults_only = self.faults_filter_active();
        let mut cache = self.rows_cache.borrow_mut();
        let rows_rev = cache.rows_rev;
        let width = |s: &str| u16::try_from(s.width()).unwrap_or(u16::MAX);
        let same_layout = cache.column_widths.as_ref().is_some_and(|w| {
            Rc::ptr_eq(&w.headers, &headers)
                && w.filter == self.filter
                && w.faults_only == faults_only
        });

        if same_layout
            && let Some(widths) = &cache.column_widths
            && widths.rows_rev == rows_rev
            && (widths.full_scan
                || (widths.offset == offset && widths.visible_rows == visible_rows))
        {
            return widths.needed.clone();
        }

        let show_ns = self.show_namespace_column();
        let ns_off = usize::from(show_ns);
        let now = crate::columns::now_secs();
        let full_scan = cache.keys.len() <= WIDTH_FULL_SCAN_LIMIT;
        let unfiltered = self.filter.is_empty()
            && !faults_only
            && self.owner.is_none()
            && self.kind_plural != "helm";

        const MIN_VOLATILE_TIME_WIDTH: u16 = 7;
        let measure_row = |key: &RowKey,
                           obj: &DynamicObject,
                           cells: &mut crate::store::FastMap<RowKey, CellCacheEntry>,
                           needed: &mut [u16]| {
            if show_ns && let Some(slot) = needed.get_mut(0) {
                *slot = (*slot).max(width(obj.metadata.namespace.as_deref().unwrap_or_default()));
            }
            let entry = self.cell_entry(key, obj, cells, now);
            for (i, cell) in entry.cells.iter().enumerate() {
                let cell_width = if let Some(value) =
                    self.spec
                        .volatile_cached(obj, &self.kind_plural, i, now, entry.helm_updated)
                {
                    width(&value).max(MIN_VOLATILE_TIME_WIDTH)
                } else {
                    width(cell)
                };
                if let Some(slot) = needed.get_mut(i + ns_off) {
                    *slot = (*slot).max(cell_width);
                }
            }
        };

        let prev_full_scan =
            same_layout && cache.column_widths.as_ref().is_some_and(|w| w.full_scan);
        if prev_full_scan
            && full_scan
            && unfiltered
            && let Some(dirty) = cache.dirty_width_keys.take()
            && !dirty.is_empty()
            && dirty.iter().all(|k| self.store.get(k.as_str()).is_some())
        {
            let RowsCache {
                cells,
                column_widths,
                ..
            } = &mut *cache;
            if let Some(widths) = column_widths.as_mut() {
                for key_str in &dirty {
                    if let Some(obj) = self.store.get(key_str.as_str()) {
                        let key = self
                            .store
                            .key(key_str.as_str())
                            .cloned()
                            .unwrap_or_else(|| Rc::from(key_str.as_str()));
                        measure_row(&key, obj, cells, &mut widths.needed);
                    }
                }
                widths.rows_rev = rows_rev;
                let result = widths.needed.clone();
                cache.dirty_width_keys = Some(Vec::new());
                return result;
            }
        }

        let mut needed: Vec<u16> = if !full_scan
            && same_layout
            && !cache.keys.is_empty()
            && let Some(widths) = &cache.column_widths
        {
            widths.needed.clone()
        } else {
            headers.iter().map(|h| width(h)).collect()
        };

        let RowsCache { keys, cells, .. } = &mut *cache;
        if full_scan {
            for key in keys.iter() {
                if let Some(obj) = self.store.get(key.as_ref()) {
                    measure_row(key, obj, cells, &mut needed);
                }
            }
        } else {
            for key in keys.iter().skip(offset).take(visible_rows) {
                if let Some(obj) = self.store.get(key.as_ref()) {
                    measure_row(key, obj, cells, &mut needed);
                }
            }
        }
        cache.column_widths = Some(TableWidthCache {
            headers,
            filter: self.filter.clone(),
            faults_only,
            rows_rev,
            offset,
            visible_rows,
            full_scan,
            needed: needed.clone(),
        });
        cache.dirty_width_keys = Some(Vec::new());
        needed
    }

    #[cfg(test)]
    pub(crate) fn ensure_table_cell_cache(&self, rows: &[&DynamicObject]) {
        let now = crate::columns::now_secs();
        self.ensure_table_cell_cache_at(rows, now);
    }

    pub(crate) fn ensure_table_cell_cache_at(&self, rows: &[&DynamicObject], now: i64) {
        let mut cache = self.rows_cache.borrow_mut();
        for obj in rows {
            let key = self.key_of(obj);
            let key = self
                .store
                .key(&key)
                .cloned()
                .unwrap_or_else(|| Rc::from(key));
            self.cell_entry(&key, obj, &mut cache.cells, now);
        }
    }

    pub(crate) fn table_cell_cache(&self) -> TableCellCache<'_> {
        TableCellCache {
            cache: self.rows_cache.borrow(),
        }
    }

    pub fn display_headers(&self) -> Rc<[String]> {
        let namespace = self.show_namespace_column();
        if let Some(c) = self.header_cache.borrow().as_ref()
            && c.namespace == namespace
            && c.spec_rev == self.spec_rev
        {
            return Rc::clone(&c.headers);
        }

        let mut h = self.spec.headers();
        if namespace {
            h.insert(0, "NAMESPACE".into());
        }

        let headers: Rc<[String]> = Rc::from(h);
        *self.header_cache.borrow_mut() = Some(HeaderCache {
            namespace,
            spec_rev: self.spec_rev,
            headers: Rc::clone(&headers),
        });
        headers
    }

    pub fn node_capacity_columns(&self) -> bool {
        self.kind_plural == "nodes"
            && self
                .kind
                .as_ref()
                .is_some_and(|kind| kind.ar.group.is_empty())
    }

    pub(crate) fn view_spec(&self) -> &crate::columns::ViewSpec {
        &self.spec
    }

    pub(crate) fn resolved_thresholds(&self) -> crate::thresholds::Thresholds {
        match self.kind.as_ref() {
            Some(k) => self.thresholds.resolve(&k.ar),
            None => self.thresholds.defaults(),
        }
    }

    pub(super) fn refresh_view_spec(&mut self) {
        if self.spec_namespace != self.namespace && self.sort_origin == SortOrigin::Configured {
            self.reset_sort();
        }
        let sort = match &self.sort_origin {
            SortOrigin::Selected { header, desc } => Some((header.clone(), *desc)),
            _ => self.sort_column.and_then(|i| {
                let prev_headers = self
                    .header_cache
                    .borrow()
                    .as_ref()
                    .filter(|c| c.spec_rev == self.spec_rev)
                    .map(|c| Rc::clone(&c.headers));
                let headers = prev_headers.unwrap_or_else(|| self.display_headers());
                headers.get(i).cloned().map(|h| (h, self.sort_desc))
            }),
        };
        let mut warnings = crate::columns::view_warnings(
            self.kind.as_ref().map_or("", |kind| kind.ar.group.as_str()),
            &self.kind_plural,
            self.active_user_view(),
        );
        self.spec = self.build_view_spec(self.wide);
        self.pinned_columns = self.active_user_view().and_then(|v| v.pin.clone());
        warnings.extend(self.pin_warnings());
        for warning in warnings {
            if !self.config_warnings.contains(&warning) {
                self.config_warnings.push(warning);
            }
        }
        self.spec.set_node_roles(Arc::clone(&self.node_roles));
        self.spec_rev = self.spec_rev.wrapping_add(1);
        self.spec_namespace = self.namespace.clone();
        match sort {
            Some((h, desc)) => {
                self.sort_column = self.display_headers().iter().position(|x| *x == h);
                self.sort_desc = self.sort_column.is_some() && desc;
            }
            None if self.sort_column.is_some() => {
                self.sort_column = None;
                self.sort_desc = false;
            }
            None => {}
        }
        self.clear_rows_cache();
        self.col_offset = 0;
        self.col_scroll_max = 0;
    }

    fn build_view_spec(&self, wide: bool) -> crate::columns::ViewSpec {
        let group = self.kind.as_ref().map_or("", |kind| kind.ar.group.as_str());
        if self.server_table_eligible() && !self.server_table.columns.is_empty() {
            return crate::columns::build_table_spec(
                group,
                &self.kind_plural,
                &self.server_table.columns,
                wide,
            );
        }
        let resource = self.kind.as_ref().map(Kind::resource_key);
        crate::columns::build_spec(
            group,
            &self.kind_plural,
            self.active_user_view(),
            resource
                .as_ref()
                .and_then(|resource| self.crd_views.get(resource))
                .and_then(Option::as_ref),
            wide,
        )
    }

    fn pin_warnings(&self) -> Vec<String> {
        let Some(pin) = &self.pinned_columns else {
            return Vec::new();
        };
        if self.printer_columns_pending()
            || (self.server_table_eligible() && self.server_table.columns.is_empty())
        {
            return Vec::new();
        }
        let has = |headers: &[String], header: &str| headers.iter().any(|h| h == header);
        let shown = self.spec.headers();
        let missing: Vec<&String> = pin
            .iter()
            .filter(|h| *h != "NAMESPACE" && !has(&shown, h))
            .collect();
        if missing.is_empty() {
            return Vec::new();
        }
        let all = if self.wide {
            shown
        } else {
            self.build_view_spec(true).headers()
        };
        let group = self.kind.as_ref().map_or("", |kind| kind.ar.group.as_str());
        let mut view = if group.is_empty() {
            self.kind_plural.clone()
        } else {
            format!("{group}/{}", self.kind_plural)
        };
        if let Some(layout) = self.active_layout() {
            view = format!("{view}:{layout}");
        }
        missing
            .into_iter()
            .filter(|h| !has(&all, h))
            .map(|h| format!("view {view}: pin column {h} is not in this view; ignored"))
            .collect()
    }

    pub(crate) fn pinned_headers(&self) -> Option<&[String]> {
        self.pinned_columns.as_deref()
    }

    pub(super) fn view_namespace(&self) -> Option<&str> {
        self.kind.as_ref().filter(|kind| kind.namespaced)?;
        (!self.all_namespaces() && !self.namespace_is_pattern()).then_some(self.namespace.as_str())
    }

    pub(super) fn active_user_view(&self) -> Option<&crate::views::View> {
        let kind = self.native_kind()?;
        crate::views::lookup_layout(
            &self.user_views,
            &kind.ar,
            self.view_namespace(),
            self.active_layout(),
        )
    }

    pub(super) fn apply_view_sort(&mut self) {
        if self.sort_column.is_some()
            || matches!(
                self.sort_origin,
                SortOrigin::Selected { .. } | SortOrigin::Cleared
            )
        {
            return;
        }
        let specific_sort = self.active_user_view().and_then(|v| v.sort.clone());
        let is_specific = specific_sort.is_some();
        let Some((header, desc)) =
            specific_sort.or_else(|| self.user_views.get("*").and_then(|v| v.sort.clone()))
        else {
            return;
        };
        match self.display_headers().iter().position(|h| *h == header) {
            Some(i) => {
                self.sort_column = Some(i);
                self.sort_desc = desc;
                self.sort_origin = SortOrigin::Configured;
                self.invalidate_rows();
            }
            None if is_specific => {
                self.flash_warn(&format!("view sort column '{header}' not found"));
            }
            None => {}
        }
    }

    pub(super) fn toggle_wide(&mut self) {
        self.wide = !self.wide;
        self.refresh_view_spec();
        self.apply_remembered_sort();
        self.apply_view_sort();
        self.flash = format!("wide columns: {}", if self.wide { "on" } else { "off" });
        self.flash_err = false;
    }

    pub(super) fn scroll_columns(&mut self, delta: isize) {
        self.col_offset = self
            .col_offset
            .saturating_add_signed(delta * 5)
            .min(self.col_scroll_max);
    }

    pub fn show_namespace_column(&self) -> bool {
        self.kind
            .as_ref()
            .map(|k| k.namespaced && (self.all_namespaces() || self.namespace_is_pattern()))
            .unwrap_or(false)
    }

    pub fn metrics_columns(&self) -> bool {
        matches!(self.kind_plural.as_str(), "pods" | "nodes")
            && self
                .kind
                .as_ref()
                .is_some_and(|kind| kind.ar.group.is_empty())
    }

    pub(crate) fn metrics_for(&self, o: &DynamicObject) -> Option<(i64, i64)> {
        let name = o.metadata.name.clone().unwrap_or_default();
        let key = if self.kind_plural == "pods" {
            format!("{}/{}", o.metadata.namespace.as_deref().unwrap_or(""), name)
        } else {
            name
        };
        self.metrics.get(&key).copied()
    }

    pub(crate) fn metric_value(
        &self,
        obj: &DynamicObject,
        metric: crate::columns::MetricColumn,
    ) -> Option<i64> {
        let group = self.kind.as_ref().map_or("", |k| k.ar.group.as_str());
        if !metric.supported(group, &self.kind_plural) {
            return None;
        }
        metric.value(obj, self.metrics_for(obj), self.node_load_for(obj))
    }

    pub(crate) fn live_cell(&self, obj: &DynamicObject, idx: usize) -> Option<String> {
        let metric = self.spec.metric_at(idx)?;
        if metric.trend() {
            return Some(self.node_trend_cell(obj, metric.cpu()));
        }
        Some(metric.format(self.metric_value(obj, metric)))
    }

    pub fn node_load_for(&self, o: &DynamicObject) -> Option<&crate::columns::NodeLoad> {
        let name = o.metadata.name.as_deref().unwrap_or_default();
        self.node_loads
            .as_ref()
            .map(|m| m.get(name).unwrap_or(&crate::columns::NO_LOAD))
    }

    pub fn node_pods_for(&self, o: &DynamicObject) -> Option<usize> {
        self.node_load_for(o).map(|l| l.pods)
    }

    pub fn node_pods_cell(&self, o: &DynamicObject) -> String {
        match self.node_pods_for(o) {
            Some(n) => n.to_string(),
            None => "-".into(),
        }
    }

    pub(super) fn column_sort_key(&self, o: &DynamicObject, header: &str, now: i64) -> SortKey {
        if let Some(metric) = self.spec.metric(header) {
            return SortKey::Num(
                self.metric_value(o, metric)
                    .map(|v| v as f64)
                    .unwrap_or(-1.0),
            );
        }
        let source_header = self
            .spec
            .header_index(header)
            .and_then(|i| self.spec.canonical_header(i))
            .unwrap_or(header);
        if self.spec.is_user_column(header)
            && let Some(v) =
                self.spec
                    .sort_value_with_table(o, header, now, self.server_table.cells(o))
        {
            return SortKey::from(v);
        }
        match source_header {
            "NAMESPACE" => SortKey::Text(
                o.metadata
                    .namespace
                    .clone()
                    .unwrap_or_default()
                    .to_lowercase()
                    .into(),
            ),
            "AGE" => SortKey::Num(crate::columns::age_secs(o, now).unwrap_or(i64::MAX) as f64),
            "LAST-SEEN" if self.kind_plural == "events" => {
                recency_sort_key(crate::columns::event_last_seen_secs(o))
            }
            "UPDATED" => {
                recency_sort_key(crate::helm::decode_summary(o).and_then(|r| r.last_deployed_secs))
            }
            "LAST-SCHEDULE" => recency_sort_key(crate::columns::last_schedule_secs(o)),
            "DURATION" if self.kind_plural == "jobs" => {
                SortKey::Num(crate::columns::job_duration_secs(o, now).unwrap_or(i64::MAX) as f64)
            }
            "REVISION" if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") => {
                SortKey::Num(crate::helm::revision(o).unwrap_or(0) as f64)
            }
            "REVISION" if self.kind_plural == crate::rollout::VIEW => {
                SortKey::Num(crate::rollout::revision(o).unwrap_or(0) as f64)
            }
            "STATUS" if self.kind_plural == crate::rollout::VIEW => {
                SortKey::Text(Rc::from(crate::rollout::status(o, self.rollout_current())))
            }
            _ => match self.spec.sort_value(o, header, now) {
                Some(v) => SortKey::from(v),
                None => SortKey::Text(Rc::from("")),
            },
        }
    }

    pub(super) fn reset_sort(&mut self) {
        self.sort_column = None;
        self.sort_desc = false;
        self.sort_origin = SortOrigin::Unset;
    }

    pub(super) fn remember_sort(&mut self) {
        let header = self
            .sort_column
            .and_then(|i| self.display_headers().get(i).cloned());
        self.sort_origin = match &header {
            Some(header) => SortOrigin::Selected {
                header: header.clone(),
                desc: self.sort_desc,
            },
            None => SortOrigin::Cleared,
        };
        if !self.remember_sort || self.kind_plural.is_empty() {
            return;
        }
        let kind = self.kind_plural.clone();
        match header {
            Some(h) => self.sort_memory.set(&kind, &h, self.sort_desc),
            None => {
                self.sort_memory.clear(&kind);
            }
        }
        if let Some(path) = self.sort_memory_path.clone() {
            let result = match &self.state_writer {
                Some(writer) => writer.save_sort(self.sort_memory.snapshot(), path),
                None => self.sort_memory.snapshot().save(&path),
            };
            if let Err(e) = result {
                self.flash_warn(&format!("failed to save sort state: {e}"));
            }
        }
    }

    pub(super) fn apply_remembered_sort(&mut self) {
        if !self.remember_sort
            || matches!(
                self.sort_origin,
                SortOrigin::Selected { .. } | SortOrigin::Cleared
            )
            || (self.sort_column.is_some() && self.sort_origin != SortOrigin::Configured)
        {
            return;
        }
        let Some((header, desc)) = self.sort_memory.get(&self.kind_plural) else {
            return;
        };
        if let Some(i) = self.display_headers().iter().position(|h| *h == header) {
            self.sort_column = Some(i);
            self.sort_desc = desc;
            self.sort_origin = SortOrigin::Selected { header, desc };
            self.invalidate_rows();
        }
    }

    pub(super) fn toggle_sort_dir(&mut self) {
        let Some(i) = self.sort_column else {
            self.flash_warn("press S to pick a sort column first");
            return;
        };
        self.sort_desc = !self.sort_desc;
        self.invalidate_rows();
        self.remember_sort();
        let label = self.display_headers().get(i).cloned().unwrap_or_default();
        self.flash = format!(
            "sort by {label} {}",
            if self.sort_desc {
                "↓ desc"
            } else {
                "↑ asc"
            }
        );
        self.flash_err = false;
    }

    pub fn selected_ref(&self) -> Option<&DynamicObject> {
        let idx = self.table_state.selected()?;
        self.ensure_rows_cache();
        let cache = self.rows_cache.borrow();
        self.store.get(cache.keys.get(idx)?.as_ref())
    }

    pub fn selected(&self) -> Option<DynamicObject> {
        self.selected_ref().cloned()
    }

    pub(super) fn selected_key(&self) -> Option<String> {
        self.selected_ref().map(|o| self.key_of(o))
    }

    pub(super) fn row_index(&self, key: &str) -> Option<usize> {
        self.ensure_rows_cache();
        self.rows_cache
            .borrow()
            .keys
            .iter()
            .position(|k| k.as_ref() == key)
    }

    pub(super) fn filter_anchor(&self) -> Option<String> {
        match &self.filter_reselect {
            Some(pending)
                if pending.generation == self.generation
                    && self.table_state.selected() == Some(pending.index) =>
            {
                Some(pending.key.clone())
            }
            _ => self.selected_key(),
        }
    }

    pub(super) fn reselect_after_filter(&mut self, key: Option<String>) {
        self.reselect_after_filter_or(key, None);
    }

    pub(super) fn reselect_after_filter_or(
        &mut self,
        primary: Option<String>,
        fallback: Option<String>,
    ) {
        self.invalidate_rows();
        let chosen = primary
            .as_deref()
            .and_then(|key| self.row_index(key).map(|index| (key.to_string(), index)))
            .or_else(|| {
                fallback
                    .as_deref()
                    .and_then(|key| self.row_index(key).map(|index| (key.to_string(), index)))
            });
        match chosen {
            Some((key, index)) => {
                self.table_state.select(Some(index));
                self.filter_reselect = (!self.store.synced).then_some(FilterReselect {
                    generation: self.generation,
                    key,
                    index,
                });
            }
            None => {
                self.table_state.select(Some(0));
                let key = primary.or(fallback);
                self.filter_reselect = key
                    .filter(|key| !self.store.synced && self.store.get(key).is_none())
                    .map(|key| FilterReselect {
                        generation: self.generation,
                        key,
                        index: 0,
                    });
            }
        }
    }

    pub(super) fn drop_moved_filter_reselect(&mut self) {
        if self.filter_reselect.as_ref().is_some_and(|pending| {
            pending.generation != self.generation
                || self.table_state.selected() != Some(pending.index)
        }) {
            self.filter_reselect = None;
        }
    }

    pub(super) fn finish_filter_reselect(&mut self) -> bool {
        self.drop_moved_filter_reselect();
        if self.filter_reselect.is_none() {
            return false;
        }
        if !self.store.synced {
            return true;
        }
        if let Some(pending) = self.filter_reselect.take() {
            let index = self.row_index(&pending.key).unwrap_or(0);
            self.table_state.select(Some(index));
        }
        true
    }

    pub fn selected_row_fields(&self) -> Vec<(String, String)> {
        let Some(obj) = self.selected_ref() else {
            return Vec::new();
        };
        let mut values: Vec<String> = Vec::new();
        if self.show_namespace_column() {
            values.push(obj.metadata.namespace.clone().unwrap_or_default());
        }
        let now = crate::columns::now_secs();
        let (cells, _, helm_updated) =
            self.spec
                .cells_with_helm_time(obj, now, self.server_table.cells(obj));
        for (i, cell) in cells.into_iter().enumerate() {
            values.push(
                self.live_cell(obj, i)
                    .or_else(|| {
                        self.spec
                            .volatile_cached(obj, &self.kind_plural, i, now, helm_updated)
                    })
                    .unwrap_or(cell),
            );
        }
        self.display_headers()
            .iter()
            .cloned()
            .zip(values)
            .filter(|(_, v)| !v.is_empty())
            .collect()
    }

    pub fn confirm_allows_force_toggle(&self) -> bool {
        matches!(self.confirm_action, Some(ConfirmAction::Delete { .. }))
    }

    pub(super) fn toggle_mark(&mut self) {
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let key = self.key_of(obj);
        if self.marked.remove(&key) {
            if self.mark_anchor.as_ref() == Some(&key) {
                self.mark_anchor = None;
            }
        } else {
            self.marked.insert(key.clone());
            self.mark_anchor = Some(key);
        }
    }

    pub(super) fn clear_marks(&mut self) {
        self.marked.clear();
        self.mark_anchor = None;
    }

    pub(super) fn mark_range(&mut self) {
        let keys: Vec<String> = self.rows().iter().map(|obj| self.key_of(obj)).collect();
        let Some(current) = self
            .table_state
            .selected()
            .filter(|&index| index < keys.len())
        else {
            return;
        };
        let anchor = self
            .mark_anchor
            .as_ref()
            .filter(|key| self.marked.contains(*key))
            .and_then(|key| keys.iter().position(|k| k == key))
            .unwrap_or(current);
        for key in &keys[anchor.min(current)..=anchor.max(current)] {
            self.marked.insert(key.clone());
        }
    }

    pub(super) fn action_targets(&self) -> Vec<(String, String)> {
        let to_pair = |o: &DynamicObject| {
            (
                o.metadata.name.clone().unwrap_or_default(),
                o.metadata.namespace.clone().unwrap_or_default(),
            )
        };
        if self.marked.is_empty() {
            return self.selected_ref().map(to_pair).into_iter().collect();
        }
        self.rows()
            .iter()
            .filter(|o| self.marked.contains(&self.key_of(o)) && self.in_row_focus(o))
            .map(|o| to_pair(o))
            .collect()
    }

    pub(super) fn helm_action_targets(&self) -> Vec<(String, String)> {
        let to_pair = |o: &DynamicObject| {
            (
                crate::helm::release_name(o).unwrap_or_default().to_string(),
                o.metadata.namespace.clone().unwrap_or_default(),
            )
        };
        if self.marked.is_empty() {
            return self.selected_ref().map(to_pair).into_iter().collect();
        }
        self.rows()
            .iter()
            .filter(|o| self.marked.contains(&self.key_of(o)) && self.in_row_focus(o))
            .map(|o| to_pair(o))
            .collect()
    }

    pub(super) fn node_action_targets(&self) -> Vec<String> {
        self.action_targets()
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| !name.is_empty())
            .collect()
    }

    pub(super) fn extend_selection(&mut self, delta: i32) {
        let rows: Vec<_> = self
            .rows()
            .iter()
            .map(|obj| (self.key_of(obj), obj.metadata.uid.clone()))
            .collect();
        if rows.is_empty() {
            self.range_selection = None;
            return;
        }
        let current = self.table_state.selected().unwrap_or(0).min(rows.len() - 1);
        if self
            .range_selection
            .as_ref()
            .is_none_or(|range| range.rows != rows)
        {
            self.range_selection = Some(RangeSelection {
                anchor: current,
                rows,
                previous_marks: self.marked.clone(),
            });
        }
        let range = self.range_selection.as_ref().unwrap();
        let next = current
            .saturating_add_signed(delta as isize)
            .min(range.rows.len() - 1);
        self.marked.clone_from(&range.previous_marks);
        for (key, _) in &range.rows[range.anchor.min(next)..=range.anchor.max(next)] {
            self.marked.insert(key.clone());
        }
        self.table_state.select(Some(next));
    }

    pub(super) fn move_selection(&mut self, delta: i32) {
        let Some(last) = self.row_count().checked_sub(1) else {
            return;
        };
        let next = match self.table_state.selected() {
            Some(cur) => cur.saturating_add_signed(delta as isize),
            None if delta > 0 => (delta as usize) - 1,
            None => 0,
        }
        .min(last);
        self.table_state.select(Some(next));
    }

    pub(super) fn move_page(&mut self, pages: i32) {
        let page = self.table_page_rows.max(1) as i32;
        self.move_selection(pages.saturating_mul(page));
    }

    pub(super) fn move_half_page(&mut self, pages: i32) {
        let half = Action::HalfPageDown.page_size(self.table_page_rows) as i32;
        self.move_selection(pages.saturating_mul(half));
    }
}

fn recency_sort_key(secs: Option<i64>) -> SortKey {
    SortKey::Num(secs.map_or(f64::INFINITY, |s| -(s as f64)))
}

fn pod_has_faults(o: &DynamicObject) -> bool {
    if o.metadata.deletion_timestamp.is_some() {
        return true;
    }
    let d = &o.data;
    match d.pointer("/status/phase").and_then(Value::as_str) {
        Some("Succeeded") => return false,
        Some("Running") => {}
        _ => return true,
    }
    let condition_ready = |kind: &str| {
        d.pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|conditions| {
                conditions.iter().any(|c| {
                    c.get("type").and_then(Value::as_str) == Some(kind)
                        && c.get("status").and_then(Value::as_str) == Some("True")
                })
            })
    };
    if !condition_ready("Ready") {
        return true;
    }
    if d.pointer("/spec/readinessGates")
        .and_then(Value::as_array)
        .is_some_and(|gates| {
            gates.iter().any(|gate| {
                gate.get("conditionType")
                    .and_then(Value::as_str)
                    .is_none_or(|kind| !condition_ready(kind))
            })
        })
    {
        return true;
    }
    let Some(statuses) = d
        .pointer("/status/containerStatuses")
        .and_then(Value::as_array)
    else {
        return true;
    };
    if statuses.is_empty()
        || statuses.iter().any(|c| {
            c.get("ready").and_then(Value::as_bool) != Some(true)
                || c.pointer("/state/running").is_none()
        })
        || d.pointer("/spec/containers")
            .and_then(Value::as_array)
            .is_some_and(|containers| containers.len() != statuses.len())
    {
        return true;
    }
    d.pointer("/spec/initContainers")
        .and_then(Value::as_array)
        .is_some_and(|containers| {
            containers.iter().any(|container| {
                let status = d
                    .pointer("/status/initContainerStatuses")
                    .and_then(Value::as_array)
                    .and_then(|statuses| {
                        statuses
                            .iter()
                            .find(|s| s.get("name") == container.get("name"))
                    });
                status.is_none_or(|s| {
                    if container.get("restartPolicy").and_then(Value::as_str) == Some("Always") {
                        s.get("ready").and_then(Value::as_bool) != Some(true)
                            || s.pointer("/state/running").is_none()
                    } else {
                        s.pointer("/state/terminated/exitCode")
                            .and_then(Value::as_i64)
                            != Some(0)
                    }
                })
            })
        })
}
