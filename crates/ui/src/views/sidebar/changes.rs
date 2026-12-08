//! The Changes list: groups (Conflicts, Staged, Changes, Untracked) with a
//! count and a dotted trail, then file rows as pills. Rows are absolutely
//! positioned and keyed by path, so when a file moves group it glides there
//! (FLIP) instead of jumping.

use std::collections::HashSet;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, FontWeight, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, Styled, Window, div, prelude::*, px,
};

use super::{
    ContextTarget, DiscardSelected, RowKey, SelectAll, SelectNext, SelectPrev, SidebarView,
    ToggleInclude,
};
use wackdepot_core::stage::ConflictSide;

use crate::components::button::icon_button;
use crate::components::mark::{Check, checkbox, status_mark};
use crate::components::menu::{Popover, menu_row, menu_separator, popover};
use crate::components::misc::{empty_state, rolling_count};
use crate::components::seam::trail;
use crate::icons::icon;
use crate::model::{Bucket, ConfirmAction, Selection};
use crate::motion::{EASE, id, spring};
use crate::theme::{ActiveTheme, metrics};

struct Row {
    key: RowKey,
    y: f32,
    h: f32,
}

/// Past this many rows the FLIP glides and entrance tweens switch off:
/// they're invisible in a list that long, and spring bookkeeping for
/// thousands of rows is its own cost. Scrolling, selecting and rendering
/// all stay live — rows just stop gliding.
const ANIMATE_MAX_ROWS: usize = 400;

/// The laid-out rows for one snapshot + collapse state, built once and
/// reused every frame until either changes. Before this cache the list
/// rebuilt — and cloned — every row's key on every frame, and compared
/// the FLIP maps by scanning rows quadratically.
pub(super) struct Layout {
    /// The snapshot these rows came from — also the cache key (compared
    /// by `Arc` identity); holding it keeps the pointer stable.
    snap: Arc<crate::model::Snapshot>,
    collapsed: u8,
    rows: Arc<Vec<Row>>,
    total: f32,
    /// Under the animation cap when built.
    animate: bool,
    /// Rows with no position in the previous layout — they animate in.
    /// Empty when `animate` is off.
    fresh: HashSet<RowKey>,
    /// Built before the first paint finished — fresh rows stagger in.
    entrance: bool,
}

/// The pseudo-bucket standing in for the merged Changes group in
/// `RowKey::Group` and `collapsed` — the real buckets merged into it.
const CHANGES_GROUP: Bucket = Bucket::Unstaged;

impl SidebarView {
    fn collapsed_mask(&self) -> u8 {
        let mut mask = 0u8;
        for b in [Bucket::Conflicted, CHANGES_GROUP] {
            if self.collapsed.contains(&b) {
                mask |= 1 << (b as u8);
            }
        }
        mask
    }

    /// The rows for the current snapshot, rebuilding only when the
    /// snapshot or the collapsed groups changed. FLIP comparisons run
    /// here — once per layout, not once per frame.
    fn ensure_layout(&mut self, cx: &Context<Self>) -> Arc<Vec<Row>> {
        let model = self.model.read(cx);
        let snap = model.snap.clone();
        let mask = self.collapsed_mask();
        if let Some(c) = &self.layout_cache
            && Arc::ptr_eq(&c.snap, &snap)
            && c.collapsed == mask
        {
            return c.rows.clone();
        }

        let files = model.files();
        let mut rows = Vec::new();
        let mut y = 0.0f32;
        let group = |b: Bucket,
                     files: &[(Bucket, wackdepot_core::status::FileChange)],
                     rows: &mut Vec<Row>,
                     y: &mut f32| {
            if files.is_empty() {
                return;
            }
            if !rows.is_empty() {
                *y += 6.0;
            }
            rows.push(Row {
                key: RowKey::Group(b),
                y: *y,
                h: metrics::GROUP_H,
            });
            *y += metrics::GROUP_H;
            if self.collapsed.contains(&b) {
                return;
            }
            for (fb, f) in files {
                rows.push(Row {
                    key: RowKey::File(f.path.clone(), *fb),
                    y: *y,
                    h: metrics::ROW_H,
                });
                *y += metrics::ROW_H;
            }
        };
        if let Some(s) = snap.status.as_ref()
            && !s.conflicted.is_empty()
        {
            let list: Vec<(Bucket, wackdepot_core::status::FileChange)> = s
                .conflicted
                .iter()
                .map(|f| (Bucket::Conflicted, f.clone()))
                .collect();
            group(Bucket::Conflicted, &list, &mut rows, &mut y);
        }
        group(CHANGES_GROUP, &files.rows, &mut rows, &mut y);

        let animate = rows.len() < ANIMATE_MAX_ROWS;
        // FLIP: rows that existed before start where they were. A path
        // identifies its row across buckets (staging moves it Unstaged →
        // Staged), so positions track by path, not by full key.
        let mut fresh = HashSet::new();
        if let Some(old) = &self.layout_cache {
            let old_files: std::collections::HashMap<&str, f32> = old
                .rows
                .iter()
                .filter_map(|r| match &r.key {
                    RowKey::File(p, _) => Some((p.as_str(), r.y)),
                    RowKey::Group(_) => None,
                })
                .collect();
            let old_groups: std::collections::HashMap<Bucket, f32> = old
                .rows
                .iter()
                .filter_map(|r| match &r.key {
                    RowKey::Group(b) => Some((*b, r.y)),
                    RowKey::File(..) => None,
                })
                .collect();
            for r in &rows {
                let old_y = match &r.key {
                    RowKey::File(p, _) => old_files.get(p.as_str()).copied(),
                    RowKey::Group(b) => old_groups.get(b).copied(),
                };
                match old_y {
                    Some(oy) if animate && (oy - r.y).abs() > 0.5 => {
                        self.motion
                            .kick(("dy", id(&r.key)), oy - r.y, 0.0, spring::FLY);
                    }
                    None => {
                        fresh.insert(r.key.clone());
                    }
                    _ => {}
                }
            }
        } else {
            fresh = rows.iter().map(|r| r.key.clone()).collect();
        }
        if !animate {
            fresh.clear();
        }
        let rows = Arc::new(rows);
        self.layout_cache = Some(Layout {
            snap,
            collapsed: mask,
            rows: rows.clone(),
            total: y,
            animate,
            fresh,
            entrance: !self.seen,
        });
        rows
    }

    /// The files in display order (for keyboard movement).
    fn visible_files(&self, cx: &Context<Self>) -> Vec<(String, Bucket)> {
        let model = self.model.read(cx);
        let mut out: Vec<(String, Bucket)> = Vec::new();
        if !self.collapsed.contains(&Bucket::Conflicted) {
            out.extend(
                model
                    .snap
                    .bucket(Bucket::Conflicted)
                    .iter()
                    .map(|f| (f.path.clone(), Bucket::Conflicted)),
            );
        }
        if !self.collapsed.contains(&CHANGES_GROUP) {
            out.extend(model.files().rows.iter().map(|(b, f)| (f.path.clone(), *b)));
        }
        out
    }

    pub(super) fn step_file(&mut self, delta: isize, cx: &mut Context<Self>) {
        // Step along the cached layout's file rows directly — cloning the
        // whole visible-file list per keypress is a cost big repos feel.
        let Some(cache) = &self.layout_cache else {
            return;
        };
        let file_rows: Vec<&RowKey> = cache
            .rows
            .iter()
            .filter_map(|r| match &r.key {
                k @ RowKey::File(..) => Some(k),
                RowKey::Group(_) => None,
            })
            .collect();
        if file_rows.is_empty() {
            return;
        }
        let current = match &self.model.read(cx).selection {
            Some(Selection::File { path, bucket }) => file_rows
                .iter()
                .position(|k| **k == RowKey::File(path.clone(), *bucket)),
            _ => None,
        };
        let next = match current {
            Some(i) => (i as isize + delta).clamp(0, file_rows.len() as isize - 1) as usize,
            None => 0,
        };
        let RowKey::File(path, bucket) = file_rows[next].clone() else {
            return;
        };
        self.model.update(cx, |m, cx| {
            m.select(Some(Selection::File { path, bucket }), cx)
        });
        self.scroll_selected_into_view(cx);
    }

    fn scroll_selected_into_view(&self, cx: &Context<Self>) {
        let Some(Selection::File { path, bucket }) = self.model.read(cx).selection.clone() else {
            return;
        };
        let target = RowKey::File(path, bucket);
        let Some(cache) = &self.layout_cache else {
            return;
        };
        let Some(row) = cache.rows.iter().find(|r| r.key == target) else {
            return;
        };
        let view_h = f32::from(self.scroll.bounds().size.height);
        let top = -f32::from(self.scroll.offset().y);
        if row.y < top {
            self.scroll.set_offset(gpui::point(px(0.), px(-row.y)));
        } else if row.y + row.h > top + view_h && view_h > 0.0 {
            self.scroll
                .set_offset(gpui::point(px(0.), px(-(row.y + row.h - view_h))));
        }
    }

    /// Space: the whole selection goes one way — any included file means
    /// all-out, all-excluded brings them all back in.
    fn toggle_selected(&mut self, cx: &mut Context<Self>) {
        if self.model.read(cx).tab != crate::model::Tab::Changes || self.context.is_some() {
            return;
        }
        let picked: Vec<(String, Bucket)> = {
            let model = self.model.read(cx);
            model
                .selected_files
                .iter()
                .filter_map(|p| model.bucket_of(p).map(|b| (p.clone(), b)))
                .collect()
        };
        if picked.is_empty() {
            return;
        }
        if picked.len() == 1 {
            let (path, bucket) = picked.into_iter().next().expect("len checked");
            self.model
                .update(cx, |m, cx| m.toggle_include(path, bucket, cx));
            return;
        }
        let (unconflicted, conflicted): (Vec<_>, Vec<_>) = picked
            .into_iter()
            .partition(|(_, b)| *b != Bucket::Conflicted);
        let excluded = self.model.read(cx).excluded.clone();
        let include =
            !unconflicted.is_empty() && unconflicted.iter().all(|(p, _)| excluded.contains(p));
        self.model.update(cx, |m, cx| {
            if !unconflicted.is_empty() {
                m.set_paths_included(
                    &unconflicted
                        .iter()
                        .map(|(p, _)| p.clone())
                        .collect::<Vec<_>>(),
                    include,
                    cx,
                );
            }
            if !conflicted.is_empty() {
                m.mark_resolved(conflicted.into_iter().map(|(p, _)| p).collect(), cx);
            }
        });
    }

    /// Ask to discard `path` — and every selected row when `path` is part
    /// of a multi-selection (hover pill, context menu, ⌘⌫ all route here).
    pub(super) fn ask_discard(&mut self, path: String, bucket: Bucket, cx: &mut Context<Self>) {
        let mut tracked: Vec<String>;
        let mut untracked: Vec<String>;
        {
            let model = self.model.read(cx);
            if model.selected_files.contains(&path) && model.selected_files.len() > 1 {
                tracked = Vec::new();
                untracked = Vec::new();
                for p in &model.selected_files {
                    match model.bucket_of(p) {
                        // Conflicted rows can't be restored — they sit out.
                        Some(Bucket::Conflicted) | None => {}
                        Some(Bucket::Untracked) => untracked.push(p.clone()),
                        _ => tracked.push(p.clone()),
                    }
                }
            } else {
                tracked = Vec::new();
                untracked = Vec::new();
                if bucket == Bucket::Untracked {
                    untracked.push(path.clone());
                } else {
                    tracked.push(path.clone());
                }
            }
        }
        if tracked.is_empty() && untracked.is_empty() {
            // Every picked row is conflicted — nothing here can go.
            return;
        }
        let action = if tracked.len() + untracked.len() == 1 {
            if let Some(p) = untracked.into_iter().next() {
                ConfirmAction::TrashFile { path: p }
            } else {
                // Any tracked row — even one only staged — drops everything.
                ConfirmAction::DiscardFile {
                    path: tracked.into_iter().next().expect("len checked"),
                }
            }
        } else {
            ConfirmAction::DiscardFiles { tracked, untracked }
        };
        self.overlays
            .update(cx, |o, cx| o.confirm(action, None, cx));
    }

    /// ⌘⌫: discard the current file selection (conflicted rows can't go).
    fn discard_selected(&mut self, cx: &mut Context<Self>) {
        if self.model.read(cx).tab != crate::model::Tab::Changes || self.context.is_some() {
            return;
        }
        let target = {
            let model = self.model.read(cx);
            model.selected_files.iter().find_map(|p| {
                model
                    .bucket_of(p)
                    .filter(|b| *b != Bucket::Conflicted)
                    .map(|b| (p.clone(), b))
            })
        };
        if let Some((path, bucket)) = target {
            self.ask_discard(path, bucket, cx);
        }
    }

    /// ⌘A: every visible file row.
    fn select_all(&mut self, cx: &mut Context<Self>) {
        if self.model.read(cx).tab != crate::model::Tab::Changes || self.context.is_some() {
            return;
        }
        let order = self.visible_files(cx);
        self.model
            .update(cx, |m, cx| m.select_all_files(&order, cx));
    }

    pub(super) fn changes_list(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loaded = self.model.read(cx).loaded;
        let changed = self.model.read(cx).snap.changed_count();
        if loaded && changed == 0 {
            return div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    empty_state("check", "No changes")
                        .body("The working tree is clean. Edits you make show up here.")
                        .art(crate::components::mascot::mascot("clean-mascot").size(56.)),
                )
                .into_any_element();
        }

        let rows = self.ensure_layout(cx);
        let Some(layout) = &self.layout_cache else {
            return div().flex_1().into_any_element();
        };
        let (total, animate, entrance) = (layout.total, layout.animate, layout.entrance);
        let fresh: std::collections::HashSet<u64> = layout.fresh.iter().map(id).collect();
        let model = self.model.read(cx);
        let snap = model.snap.clone();
        let files = model.files();
        let selected_files = model.selected_files.clone();
        let loaded = model.loaded;

        // Only rows near the viewport are built — motion sampling happens
        // after the cull, so a 10k-row list costs the visible dozen.
        let view_h = f32::from(self.scroll.bounds().size.height);
        let top = -f32::from(self.scroll.offset().y);
        let (lo, hi) = if view_h > 0.0 {
            (top - 300.0, top + view_h + 300.0)
        } else {
            (0.0, 2400.0)
        };

        let mut children: Vec<AnyElement> = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            // A row in flight may be offset toward its old position — cull
            // on the layout position (the envelope of both).
            if r.y + r.h < lo - 200.0 || r.y > hi + 200.0 {
                continue;
            }
            let (dy, opacity, dx) = if !animate {
                (0.0, 1.0, 0.0)
            } else {
                let dy = self.motion.spring(("dy", id(&r.key)), 0.0, spring::FLY);
                let is_fresh = fresh.contains(&id(&r.key));
                let delay = if entrance {
                    (i.min(10) as f32) * 24.0
                } else {
                    0.0
                };
                if is_fresh && loaded {
                    (
                        dy,
                        self.motion
                            .tween_from(("in", id(&r.key)), 0.0, 1.0, 200.0, delay, EASE),
                        self.motion
                            .tween_from(("inx", id(&r.key)), 8.0, 0.0, 240.0, delay, EASE),
                    )
                } else {
                    (
                        dy,
                        self.motion.tween(("in", id(&r.key)), 1.0, 1.0, EASE),
                        self.motion.tween(("inx", id(&r.key)), 0.0, 1.0, EASE),
                    )
                }
            };
            let y = r.y + dy;
            if y + r.h < lo || y > hi {
                continue;
            }
            let el = match &r.key {
                RowKey::Group(b) => {
                    let n = if *b == CHANGES_GROUP {
                        files.rows.len()
                    } else {
                        snap.bucket(*b).len()
                    };
                    self.group_row(*b, n, cx).into_any_element()
                }
                RowKey::File(path, b) => {
                    let selected = selected_files.contains(path);
                    let change = if *b == Bucket::Conflicted {
                        snap.bucket(Bucket::Conflicted)
                            .iter()
                            .find(|f| &f.path == path)
                            .cloned()
                    } else {
                        files.pos.get(path).map(|i| files.rows[*i].1.clone())
                    };
                    match change {
                        Some(change) => self
                            .file_row(path, *b, &change, selected, i, cx)
                            .into_any_element(),
                        None => div().into_any_element(),
                    }
                }
            };
            children.push(
                div()
                    .absolute()
                    .left(px(dx))
                    .right(px(-dx))
                    .top(px(y))
                    .h(px(r.h))
                    .opacity(opacity.clamp(0.0, 1.0))
                    .child(el)
                    .into_any_element(),
            );
        }
        if loaded {
            self.seen = true;
        }

        let _ = window;
        div()
            .id("changes-scroll")
            .key_context("FileList")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &SelectPrev, window, cx| {
                this.step(-1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectNext, window, cx| {
                this.step(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleInclude, _, cx| this.toggle_selected(cx)))
            .on_action(cx.listener(|this, _: &DiscardSelected, _, cx| this.discard_selected(cx)))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.focus_list(window, cx)),
            )
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(total.max(1.0)))
                    .children(children),
            )
            .into_any_element()
    }

    fn group_row(&self, b: Bucket, n: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let collapsed = self.collapsed.contains(&b);
        let model = self.model.read(cx);
        let title = b.title();
        // The merged group's master checkbox: off when nothing will
        // commit, on when everything does, dash between.
        let master = if b == CHANGES_GROUP {
            let files = model.files();
            let included = model.included_count();
            let partial = files.rows.iter().any(|(_, f)| {
                !model.excluded.contains(&f.path) && files.partials.contains(&f.path)
            });
            let state = if included == 0 {
                Check::Off
            } else if included < n || partial {
                Check::Mixed
            } else {
                Check::On
            };
            let m = self.model.clone();
            Some(
                checkbox(("group-check", b as usize), state).on_click(move |_, _, cx| {
                    m.update(cx, |m, cx| {
                        // Anything less than "all in" means "in".
                        m.set_all_included(state != Check::On, cx)
                    })
                }),
            )
        } else {
            None
        };
        let m = self.model.clone();
        let hot = self.hot == Some(RowKey::Group(b));
        let key = RowKey::Group(b);
        div()
            .id(("group", b as usize))
            .size_full()
            .flex()
            .items_center()
            .gap(px(7.))
            .px(px(8.))
            .cursor_pointer()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hot = Some(key.clone());
                } else if this.hot == Some(key.clone()) {
                    this.hot = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !this.collapsed.remove(&b) {
                    this.collapsed.insert(b);
                }
                cx.notify();
            }))
            .child(
                icon(if collapsed { "chevron" } else { "chevron-down" })
                    .size(px(11.))
                    .text_color(t.text_faint),
            )
            .children(master)
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if b == Bucket::Conflicted {
                        t.sem.warning
                    } else {
                        t.text_dim
                    })
                    .child(title),
            )
            .child(rolling_count(("group-count", b as usize), n, cx))
            .child(trail())
            .when(b == Bucket::Conflicted && hot, |el| {
                // The only bulk act left: marking every conflict resolved.
                el.child(
                    div()
                        .id("group-act")
                        .flex_none()
                        .px(px(8.))
                        .h(px(22.))
                        .flex()
                        .items_center()
                        .rounded_full()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.text_dim)
                        .hover(|s| s.bg(t.hover()).text_color(t.text))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            m.update(cx, |m, cx| m.stage_group(b, cx));
                        })
                        .child("Mark all resolved"),
                )
            })
    }

    fn file_row(
        &self,
        path: &str,
        b: Bucket,
        change: &wackdepot_core::status::FileChange,
        selected: bool,
        i: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = cx.theme().clone();
        let model = self.model.read(cx);
        let excluded = model.excluded.contains(path);
        let partial = model.files().partials.contains(path);
        let check = if b == Bucket::Conflicted || excluded {
            Check::Off
        } else if partial {
            Check::Mixed
        } else {
            Check::On
        };
        let letter = match b {
            Bucket::Untracked => '?',
            Bucket::Conflicted => 'U',
            Bucket::Staged => change.x,
            _ => change.y,
        };
        let letter = if letter == 'T' { 'M' } else { letter };
        let (dir, name) = match path.rfind('/') {
            Some(i) => (&path[..=i], &path[i + 1..]),
            None => ("", path),
        };
        let stat = model.snap.line_stat(b, path);
        let (p1, p_check, p3) = (path.to_string(), path.to_string(), path.to_string());
        let m = self.model.clone();
        let entity = cx.entity();

        // The hover pill — mounted only while the row is hovered, so it
        // can't flicker (no group_hover) nor eat clicks while invisible.
        let mut actions = div()
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(2.))
            .rounded_full()
            .bg(t.elevated)
            .shadow(t.shadow_pop());
        if b == Bucket::Conflicted {
            actions =
                actions.child(icon_button(("resolve", i), "check").small().on_click(
                    move |_, _, cx| m.update(cx, |m, cx| m.toggle_stage(p1.clone(), b, cx)),
                ));
        } else {
            // A conflicted path can't be "discarded" (`git restore` refuses
            // unmerged paths) — its outs are ours/theirs/resolve instead.
            let e = entity.clone();
            let p2 = path.to_string();
            actions = actions.child(icon_button(("discard", i), "trash").small().on_click(
                move |_, _, cx| {
                    e.update(cx, |s, cx| s.ask_discard(p2.clone(), b, cx));
                },
            ));
        }

        let hot = self.hot.as_ref() == Some(&RowKey::File(path.to_string(), b));
        let row_key = RowKey::File(path.to_string(), b);
        let m2 = self.model.clone();
        let mut row = div()
            .id(("file", i))
            .mx(px(2.))
            .h(px(metrics::ROW_H - 2.))
            .mt(px(1.))
            .flex()
            .items_center()
            .gap(px(7.))
            .px(px(9.))
            .rounded_full()
            .cursor_pointer()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    if this.hot.as_ref() != Some(&row_key) {
                        this.hot = Some(row_key.clone());
                        cx.notify();
                    }
                } else if this.hot.as_ref() == Some(&row_key) {
                    this.hot = None;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                this.focus_list(window, cx);
                let order = this.visible_files(cx);
                this.model.update(cx, |m, cx| {
                    m.click_file(p3.clone(), b, e.modifiers(), &order, cx)
                });
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let path = path.to_string();
                    move |this, e: &MouseDownEvent, _, cx| {
                        // A right-click inside the selection keeps the
                        // set (its menu acts on all); outside it picks
                        // just this row, like Finder.
                        if !this.model.read(cx).selected_files.contains(&path) {
                            this.model.update(cx, |m, cx| {
                                m.select(
                                    Some(Selection::File {
                                        path: path.clone(),
                                        bucket: b,
                                    }),
                                    cx,
                                )
                            });
                        }
                        this.context = Some((
                            e.position,
                            ContextTarget::File {
                                path: path.clone(),
                                bucket: b,
                            },
                        ));
                        cx.notify();
                    }
                }),
            )
            .child(
                checkbox(("check", i), check)
                    .disabled(b == Bucket::Conflicted)
                    .on_click(move |_, _, cx| {
                        m2.update(cx, |m, cx| m.toggle_include(p_check.clone(), b, cx))
                    }),
            )
            .child(status_mark(letter))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .font_family(t.mono.clone())
                    .text_size(px(12.5))
                    .whitespace_nowrap()
                    .child(
                        // The folder truncates from its start so the name stays.
                        div()
                            .flex_shrink(1.)
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(t.text_faint)
                                    .child(dir.to_string()),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(if selected { t.text } else { t.text_body })
                            .child(name.to_string()),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .min_w(px(48.))
                    .h_full()
                    .child(
                        div()
                            .flex()
                            .gap(px(5.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .opacity(if hot { 0. } else { 1. })
                            .children(stat.and_then(|(a, _)| {
                                (a > 0).then(|| {
                                    div().text_color(t.sem.diff_add).child(format!("+{a}"))
                                })
                            }))
                            .children(stat.and_then(|(_, d)| {
                                (d > 0).then(|| {
                                    div().text_color(t.sem.diff_del).child(format!("−{d}"))
                                })
                            })),
                    )
                    .when(hot, move |el| {
                        el.child(div().absolute().right(px(-4.)).child(actions))
                    }),
            );
        if selected {
            row = row.bg(t.selected_fill()).shadow(vec![t.rim(t.accent_line)]);
        } else {
            row = row.hover(|s| s.bg(t.hover()));
        }
        row
    }

    /// The right-click menu for a file or commit row.
    pub(super) fn context_menu(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (at, target) = self.context.clone()?;
        let this = cx.entity().downgrade();
        let close = {
            let this = this.clone();
            move |cx: &mut gpui::App| {
                if let Some(t) = this.upgrade() {
                    t.update(cx, |s, cx| {
                        s.context = None;
                        cx.notify();
                    });
                }
            }
        };
        let dismiss = {
            let close = close.clone();
            move |_: &mut Window, cx: &mut gpui::App| close(cx)
        };
        let m = self.model.clone();
        let pop = popover("context").width(240.).at(at).on_dismiss(dismiss);
        let pop = match target {
            ContextTarget::File { path, bucket }
                if self.model.read(cx).selected_files.len() > 1
                    && self.model.read(cx).selected_files.contains(&path) =>
            {
                self.multi_file_menu(pop, path, bucket, close, cx)
            }
            ContextTarget::File { path, bucket } => {
                // The checkbox's word in a menu: conflicted files resolve,
                // everything else flips its include flag.
                let out = self.model.read(cx).excluded.contains(&path);
                let (label, icon_name) = match bucket {
                    Bucket::Conflicted => ("Mark resolved", "check"),
                    _ if out => ("Include in commit", "check"),
                    _ => ("Exclude from commit", "minus"),
                };
                let (m1, m2, m3) = (m.clone(), m.clone(), m.clone());
                let (pa, pb, pc, pd, pe) = (
                    path.clone(),
                    path.clone(),
                    path.clone(),
                    path.clone(),
                    path.clone(),
                );
                let (c1, c2, c3, c4, c5) = (
                    close.clone(),
                    close.clone(),
                    close.clone(),
                    close.clone(),
                    close.clone(),
                );
                let e = cx.entity();
                let mut pop = pop.child(menu_row("ctx-include", label).icon(icon_name).on_click(
                    move |_, _, cx| {
                        m1.update(cx, |m, cx| m.toggle_include(pa.clone(), bucket, cx));
                        c1(cx);
                    },
                ));
                if bucket == Bucket::Conflicted {
                    // The wholesale outs for an unmerged path. Porcelain's
                    // XY tells which side deleted it — resolving that way
                    // is `git rm`, not a checkout.
                    let change = self
                        .model
                        .read(cx)
                        .snap
                        .bucket(Bucket::Conflicted)
                        .iter()
                        .find(|f| f.path == path)
                        .cloned();
                    let (ours, theirs) = change
                        .map(|f| (f.x != 'D', f.y != 'D'))
                        .unwrap_or((true, true));
                    let mut sides: Vec<(&'static str, &'static str, ConflictSide, bool)> =
                        Vec::new();
                    if ours {
                        sides.push(("ctx-ours", "Use our version", ConflictSide::Ours, false));
                    }
                    if theirs {
                        sides.push((
                            "ctx-theirs",
                            "Use their version",
                            ConflictSide::Theirs,
                            false,
                        ));
                    }
                    if !ours || !theirs {
                        sides.push(if theirs {
                            ("ctx-del", "Keep deleted", ConflictSide::Ours, true)
                        } else {
                            ("ctx-del", "Delete file", ConflictSide::Theirs, true)
                        });
                    }
                    for (i, (id, text, side, delete)) in sides.into_iter().enumerate() {
                        let (o, p, c) = (self.overlays.clone(), path.clone(), close.clone());
                        pop = pop.child(
                            menu_row((id, i), text)
                                .icon(if delete { "trash" } else { "branch" })
                                .on_click(move |_, _, cx| {
                                    o.update(cx, |o, cx| {
                                        o.confirm(
                                            ConfirmAction::ResolveConflict {
                                                path: p.clone(),
                                                side,
                                                delete,
                                            },
                                            None,
                                            cx,
                                        )
                                    });
                                    c(cx);
                                }),
                        );
                    }
                } else {
                    pop = pop.child(
                        menu_row("ctx-discard", "Discard changes…")
                            .icon("trash")
                            .danger()
                            .on_click(move |_, _, cx| {
                                e.update(cx, |s, cx| s.ask_discard(pb.clone(), bucket, cx));
                                c2(cx);
                            }),
                    );
                }
                if bucket == Bucket::Untracked {
                    // Ignoring only makes sense untracked: on a tracked
                    // file a gitignore line silently does nothing.
                    let (m4, m5, pf, px) = (m.clone(), m.clone(), path.clone(), path.clone());
                    let (c6, c7) = (close.clone(), close.clone());
                    pop = pop.child(menu_separator(cx)).child(
                        menu_row("ctx-ignore", "Ignore file")
                            .icon("eye-off")
                            .on_click(move |_, _, cx| {
                                m4.update(cx, |m, cx| m.ignore_path(pf.clone(), false, cx));
                                c6(cx);
                            }),
                    );
                    if let Some(pattern) = wackdepot_core::gitignore::extension_pattern(&px) {
                        let label = format!("Ignore all {} files", pattern.trim_start_matches('*'));
                        pop =
                            pop.child(menu_row("ctx-ignore-ext", label).icon("eye-off").on_click(
                                move |_, _, cx| {
                                    m5.update(cx, |m, cx| m.ignore_path(px.clone(), true, cx));
                                    c7(cx);
                                },
                            ));
                    }
                }
                pop.child(menu_separator(cx))
                    .child(menu_row("ctx-copy", "Copy path").icon("copy").on_click(
                        move |_, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(pc.clone()));
                            c3(cx);
                        },
                    ))
                    .child(
                        menu_row("ctx-reveal", "Reveal in Finder")
                            .icon("folder")
                            .on_click(move |_, _, cx| {
                                m2.update(cx, |m, cx| m.reveal(&pd, cx));
                                c4(cx);
                            }),
                    )
                    .child(
                        menu_row("ctx-editor", "Open in Editor")
                            .icon("external")
                            .on_click(move |_, _, cx| {
                                // The file itself — where conflicts are
                                // resolved — not the repo root.
                                m3.update(cx, |m, cx| m.open_file_in_editor(&pe, cx));
                                c5(cx);
                            }),
                    )
            }
            ContextTarget::Commit { sha } => self.commit_menu(pop, sha, close, cx),
        };
        Some(pop.into_any_element())
    }

    /// The right-click menu for a multi-file selection: the same acts the
    /// single-row menu has, batched over every picked row.
    fn multi_file_menu(
        &mut self,
        pop: Popover,
        path: String,
        bucket: Bucket,
        close: impl Fn(&mut App) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> Popover {
        let model = self.model.read(cx);
        let files: Vec<(String, Bucket)> = model
            .selected_files
            .iter()
            .filter_map(|p| model.bucket_of(p).map(|b| (p.clone(), b)))
            .collect();
        let n = files.len();
        let conflicted: Vec<String> = files
            .iter()
            .filter(|(_, b)| *b == Bucket::Conflicted)
            .map(|(p, _)| p.clone())
            .collect();
        let rest: Vec<String> = files
            .iter()
            .filter(|(_, b)| *b != Bucket::Conflicted)
            .map(|(p, _)| p.clone())
            .collect();
        let untracked: Vec<String> = files
            .iter()
            .filter(|(_, b)| *b == Bucket::Untracked)
            .map(|(p, _)| p.clone())
            .collect();
        let all_excluded = !rest.is_empty() && rest.iter().all(|p| model.excluded.contains(p));
        let paths: Vec<String> = model.selected_files.iter().cloned().collect();
        let m = self.model.clone();
        let e = cx.entity();
        let mut pop = pop;
        if !conflicted.is_empty() {
            let (m, c, resolve) = (m.clone(), close.clone(), conflicted.clone());
            pop = pop.child(
                menu_row(
                    "ctx-resolve-all",
                    if conflicted.len() == n {
                        "Mark all resolved".to_string()
                    } else {
                        format!("Mark {} resolved", conflicted.len())
                    },
                )
                .icon("check")
                .on_click(move |_, _, cx| {
                    m.update(cx, |m, cx| m.mark_resolved(resolve.clone(), cx));
                    c(cx);
                }),
            );
        }
        if !rest.is_empty() {
            let include = all_excluded;
            let (m1, m2, m3) = (m.clone(), m.clone(), m.clone());
            let (r1, r2) = (rest.clone(), rest.clone());
            let (c1, c2, c3, c4, c5) = (
                close.clone(),
                close.clone(),
                close.clone(),
                close.clone(),
                close.clone(),
            );
            pop = pop.child(
                menu_row(
                    "ctx-include",
                    if include {
                        format!("Include {} in commit", count_label(rest.len()))
                    } else {
                        format!("Exclude {} from commit", count_label(rest.len()))
                    },
                )
                .icon(if include { "check" } else { "minus" })
                .on_click(move |_, _, cx| {
                    m1.update(cx, |m, cx| m.set_paths_included(&r1, include, cx));
                    c1(cx);
                }),
            );
            if !untracked.is_empty() {
                pop = pop.child(
                    menu_row(
                        "ctx-ignore",
                        format!("Ignore {}", count_label(untracked.len())),
                    )
                    .icon("eye-off")
                    .on_click(move |_, _, cx| {
                        m2.update(cx, |m, cx| m.ignore_paths(untracked.clone(), cx));
                        c2(cx);
                    }),
                );
            }
            pop = pop
                .child(menu_separator(cx))
                .child(
                    menu_row(
                        "ctx-discard",
                        format!("Discard {}…", count_label(rest.len())),
                    )
                    .icon("trash")
                    .danger()
                    .on_click(move |_, _, cx| {
                        e.update(cx, |s, cx| s.ask_discard(path.clone(), bucket, cx));
                        c3(cx);
                    }),
                )
                .child(menu_separator(cx))
                .child(
                    menu_row("ctx-copy", format!("Copy {} paths", n))
                        .icon("copy")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                paths.join("\n"),
                            ));
                            c4(cx);
                        }),
                )
                .child(
                    menu_row("ctx-reveal", "Reveal in Finder")
                        .icon("folder")
                        .on_click(move |_, _, cx| {
                            m3.update(cx, |m, cx| m.reveal_paths(&r2, cx));
                            c5(cx);
                        }),
                );
        } else {
            // Only conflicted rows (or vanished ones) are picked.
            let c = close.clone();
            let copy = menu_row("ctx-copy", format!("Copy {} paths", paths.len()))
                .icon("copy")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(paths.join("\n")));
                    c(cx);
                });
            if conflicted.is_empty() {
                return pop.child(copy);
            }
            pop = pop.child(menu_separator(cx)).child(copy).child(
                menu_row("ctx-reveal", "Reveal in Finder")
                    .icon("folder")
                    .on_click(move |_, _, cx| {
                        m.update(cx, |m, cx| m.reveal_paths(&conflicted, cx));
                        close(cx);
                    }),
            );
        }
        pop
    }
}

/// `3 files`/`1 file` for multi-select menu labels.
fn count_label(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}
