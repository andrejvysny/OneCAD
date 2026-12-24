//! Lays out only the rows of a long list that the user can see or reach next.
//!
//! egui lays out every row of a scroll area, on screen or not. In a list longer than
//! [`MIN_ROWS`], a row far outside the clip rectangle becomes empty space of the same size.
//! The first pass over new content still lays out every row to measure it, so the scroll range,
//! the row positions and egui's automatic widget ids are exactly those of the full list.
//!
//! A list is laid out in full while its rows are exported to assistive technology. egui offers
//! no action that scrolls a list, and neither does the iPad bridge, so a row missing from that
//! tree could not be reached at all.
use crate::bridge::Display;
use egui::{Id, Rangef, Style, Ui, vec2};
use std::{
    borrow::Borrow,
    ops::Range,
    sync::{Arc, Weak},
};

/// Lists up to this length are always laid out in full.
pub(crate) const MIN_ROWS: usize = 64;

/// Rows this close to the visible part stay laid out. Scrolling itself needs no margin: rows
/// follow the current offset.
const OVERSCAN: f32 = 96.0;

/// Content of a list that shows one immutable source, such as the displayed document, through
/// a name filter.
pub(crate) struct Listing<T = Display> {
    /// Also keeps the address from being reused, so equal pointers mean the same source.
    source: Weak<T>,
    filter: String,
}

impl<T> Listing<T> {
    pub(crate) fn new(source: &Arc<T>, filter: &str) -> Self {
        Self {
            source: Arc::downgrade(source),
            filter: filter.to_owned(),
        }
    }
}

impl<T> Clone for Listing<T> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            filter: self.filter.clone(),
        }
    }
}

impl<T> PartialEq for Listing<T> {
    fn eq(&self, other: &Self) -> bool {
        self.source.ptr_eq(&other.source) && self.filter == other.filter
    }
}

#[derive(Clone, Copy)]
struct Row {
    /// Position in the last pass, to find the row that holds the keyboard focus.
    top: f32,
    /// Distance to the next row, item spacing included.
    advance: f32,
    /// Width of the list up to and including this row.
    width: f32,
    /// Automatic ids the row used up; those of every later row follow from it.
    ids: usize,
    pinned: bool,
    /// Whether the size depends on the list's content alone and may stand in for the row.
    settled: bool,
}

/// What the size of a row depends on besides the list's content.
#[derive(Clone, PartialEq)]
struct Metrics {
    width: f32,
    pixels_per_point: f32,
    style: Arc<Style>,
}

impl Metrics {
    fn of(ui: &Ui) -> Self {
        Self {
            width: ui.available_width(),
            pixels_per_point: ui.pixels_per_point(),
            style: ui.style().clone(),
        }
    }
}

#[derive(Clone)]
struct Measured<K> {
    content: K,
    metrics: Metrics,
    rows: Vec<Row>,
}

pub(crate) struct ListWindow<K> {
    id: Id,
    /// `None` while the list is laid out in full.
    measured: Option<Measured<K>>,
    count: usize,
    next: usize,
    near: Rangef,
    /// Rows the keyboard focus can move to next.
    focus: Range<usize>,
}

impl<K: Clone + Send + Sync + 'static> ListWindow<K> {
    /// Starts a list of `count` rows. Measured sizes are reused only while `content` stays
    /// equal, so it must cover everything that decides the size of a row that is not pinned.
    pub(crate) fn begin<Q>(ui: &Ui, name: &'static str, content: &Q, count: usize) -> Self
    where
        Q: ToOwned<Owned = K> + PartialEq + ?Sized,
        K: Borrow<Q>,
    {
        let id = Id::unique(name);
        let stored = ui.data_mut(|data| data.remove_temp::<Option<Measured<K>>>(id));
        // A sizing pass shrinks every widget, so nothing it measures holds afterwards.
        let long = count > MIN_ROWS && !ui.is_sizing_pass();
        let exported = exported(ui);
        #[cfg(test)]
        let exported = testing::full(ui).unwrap_or(exported);
        // egui closes a menu as soon as the row it belongs to is not laid out.
        let full = exported || egui::Popup::is_any_open(ui.ctx());
        let measured = (long && !full).then(|| {
            let metrics = Metrics::of(ui);
            stored
                .flatten()
                .filter(|measured| {
                    measured.rows.len() == count
                        && measured.content.borrow() == content
                        && measured.metrics == metrics
                })
                .unwrap_or_else(|| Measured {
                    content: content.to_owned(),
                    metrics,
                    rows: Vec::with_capacity(count),
                })
        });
        let focus = measured
            .as_ref()
            .map_or(0..0, |measured| focus_range(ui, &measured.rows));
        Self {
            id,
            measured,
            count,
            next: 0,
            near: ui.clip_rect().y_range().expand(OVERSCAN),
            focus,
        }
    }

    /// Adds the next row. A `pinned` row is always laid out: one that is selected or being
    /// edited, or whose size depends on more than the list's content.
    pub(crate) fn row(&mut self, ui: &mut Ui, pinned: bool, add: impl FnOnce(&mut Ui)) {
        let index = self.next;
        self.next += 1;
        let top = ui.cursor().top();
        // Both ends stay as well: the focus enters the list there.
        let ends = index == 0 || index + 1 == self.count;
        let reachable = pinned || ends || self.focus.contains(&index);
        let Some(measured) = &mut self.measured else {
            return add(ui);
        };
        let before = measured.rows.get_mut(index);
        if let Some(row) = before
            && !reachable
            && row.settled
            && !self.near.intersects(Rangef::new(top, top + row.advance))
        {
            row.top = top;
            ui.allocate_space(vec2(row.width, row.advance - ui.spacing().item_spacing.y));
            // The space took one automatic id itself.
            ui.skip_ahead_auto_ids(row.ids - 1);
            return;
        }
        #[cfg(test)]
        testing::count(ui);
        let first = ui.next_auto_id();
        add(ui);
        let row = Row {
            top,
            advance: ui.cursor().top() - top,
            width: ui.min_rect().width(),
            ids: ids_since(ui, first),
            pinned,
            settled: false,
        };
        store(&mut measured.rows, index, row);
    }

    /// Keeps the measured sizes for the next pass.
    pub(crate) fn finish(self, ui: &Ui) {
        if self.measured.is_some() {
            ui.data_mut(|data| data.insert_temp(self.id, self.measured));
        }
    }
}

/// Whether this pass builds the accessibility tree; every `Ui` then has a node of its own.
fn exported(ui: &Ui) -> bool {
    ui.ctx().has_accesskit_node(ui.unique_id())
}

fn store(rows: &mut Vec<Row>, index: usize, mut row: Row) {
    // Something without a size of its own cannot be replaced by empty space.
    row.settled = !row.pinned && row.ids > 0;
    let Some(before) = rows.get_mut(index) else {
        rows.push(row);
        return;
    };
    // A settled row that changes size without new content is not settled after all.
    let same = before.advance == row.advance && before.ids == row.ids;
    row.settled &= same || !before.settled;
    *before = row;
}

/// How many automatic ids were handed out since `first` was the next one. egui only reveals
/// the next id, so count by stepping back; the step wraps around in its 64-bit counter.
fn ids_since(ui: &mut Ui, first: Id) -> usize {
    const _: () = assert!(usize::BITS == u64::BITS);
    const BACK: usize = usize::MAX;
    let mut used = 0;
    while ui.next_auto_id() != first {
        ui.skip_ahead_auto_ids(BACK);
        used += 1;
    }
    ui.skip_ahead_auto_ids(used);
    used
}

/// Someone who walks through the list with the keyboard must meet every row in order, so all
/// rows stay while one has the focus. An editor in a pinned row only needs its neighbours.
fn focus_range(ui: &Ui, rows: &[Row]) -> Range<usize> {
    match focused_row(ui, rows) {
        Some(index) if rows[index].pinned => index.saturating_sub(1)..index + 2,
        Some(_) => 0..rows.len(),
        None => 0..0,
    }
}

fn focused_row(ui: &Ui, rows: &[Row]) -> Option<usize> {
    let focused = ui.memory(|memory| memory.focused())?;
    let widget = ui
        .ctx()
        .viewport(|viewport| viewport.prev_pass.widgets.get(focused).copied())
        .filter(|widget| widget.layer_id == ui.layer_id())?;
    let y = widget.rect.center().y;
    rows.iter()
        .position(|row| (row.top..row.top + row.advance).contains(&y))
}

/// Lets tests compare against the full list and count the rows that were laid out.
#[cfg(test)]
pub(crate) mod testing {
    use egui::{Context, Id, Ui};

    fn full_id() -> Id {
        Id::unique("list-window-full")
    }
    fn count_id() -> Id {
        Id::unique("list-window-count")
    }
    /// Overrides whether long lists are laid out in full. The comparisons read what a windowed
    /// list leaves out from the accessibility tree, which alone would lay out every row.
    pub(crate) fn set_full(ctx: &Context, full: bool) {
        ctx.data_mut(|data| data.insert_temp(full_id(), full));
    }
    /// Undoes `set_full`: the list decides as it does in the application.
    pub(crate) fn unset_full(ctx: &Context) {
        ctx.data_mut(|data| data.remove_temp::<bool>(full_id()));
    }
    pub(super) fn full(ui: &Ui) -> Option<bool> {
        ui.data(|data| data.get_temp(full_id()))
    }
    pub(super) fn count(ui: &Ui) {
        ui.data_mut(|data| *data.get_temp_mut_or_default::<usize>(count_id()) += 1);
    }
    /// Rows of long lists laid out since the last call.
    pub(crate) fn take_count(ctx: &Context) -> usize {
        ctx.data_mut(|data| std::mem::take(data.get_temp_mut_or_default::<usize>(count_id())))
    }
}

#[cfg(all(test, feature = "desktop"))]
#[path = "list_window_app_tests.rs"]
mod app_tests;
#[cfg(test)]
#[path = "list_window_tests.rs"]
mod tests;
