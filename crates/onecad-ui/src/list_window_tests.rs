//! A windowed list must differ from the full one only in the rows nobody can see.
use super::*;
use egui::accesskit::{Node, NodeId};
use egui::{Context, Event, Key, Modifiers, Rect, RichText, ScrollArea, epaint::ClippedShape};
use std::collections::BTreeMap;

const HEIGHT: f32 = 220.0;
const ROWS: usize = 150;

/// One egui context per variant, so neither can lean on state the other left behind.
struct List {
    ctx: Context,
    rows: usize,
    width: f32,
    revision: u32,
    pinned: Option<usize>,
    scroll_to_pinned: bool,
}

struct Frame {
    shapes: Vec<ClippedShape>,
    nodes: BTreeMap<NodeId, Node>,
    content: egui::Vec2,
    viewport: Rect,
    offset: f32,
    laid_out: usize,
}

impl List {
    fn new(full: bool, rows: usize) -> Self {
        let ctx = Context::default();
        ctx.enable_accesskit();
        testing::set_full(&ctx, full);
        Self {
            ctx,
            rows,
            width: 260.0,
            revision: 0,
            pinned: None,
            scroll_to_pinned: false,
        }
    }

    fn frame(&self, scroll: Option<f32>, events: Vec<Event>) -> Frame {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                vec2(self.width, 400.0),
            )),
            focused: true,
            events,
            ..Default::default()
        };
        let mut area = None;
        testing::take_count(&self.ctx);
        let mut output = self.ctx.run_ui(input, |ui| {
            let _ = ui.button("above");
            let scroll_area = ScrollArea::vertical().max_height(HEIGHT).animated(false);
            let scroll_area = match scroll {
                Some(offset) => scroll_area.vertical_scroll_offset(offset),
                None => scroll_area,
            };
            area = Some(scroll_area.show(ui, |ui| self.rows(ui)));
            let _ = ui.button("below");
        });
        output.textures_delta.clear();
        let area = area.unwrap();
        let update = output.platform_output.accesskit_update.unwrap();
        Frame {
            shapes: visible(output.shapes),
            nodes: update.nodes.into_iter().collect(),
            content: area.content_size,
            viewport: area.inner_rect,
            offset: area.state.clamped_offset().y,
            laid_out: testing::take_count(&self.ctx),
        }
    }

    fn rows(&self, ui: &mut Ui) {
        let content = [self.revision];
        let mut window = ListWindow::begin(ui, "rows", content.as_slice(), self.rows);
        for index in 0..self.rows {
            let pinned = self.pinned == Some(index);
            window.row(ui, pinned, |ui| self.row(ui, index, pinned));
        }
        window.finish(ui);
    }

    /// Rows of different heights, widths and numbers of automatic ids.
    fn row(&self, ui: &mut Ui, index: usize, pinned: bool) {
        let grown = index % 7 == self.revision as usize % 7;
        let response = match index % 4 {
            0 => {
                let row = ui.horizontal_wrapped(|ui| {
                    ui.label(format!("Wrapping row {index} with a longer label"));
                    let _ = ui.button("Edit");
                    let _ = ui.button("Remove");
                });
                row.response
            }
            1 => {
                ui.label(RichText::new(format!("Tall {index}")).size(if grown {
                    27.0
                } else {
                    19.0
                }));
                ui.button("Repair")
            }
            2 => ui.label(format!("Plain {index}")),
            _ => ui.button(format!("Row {index}")),
        };
        if pinned {
            ui.label("Selected\nwith a caption");
            let _ = ui.button("Edit feature");
            if self.scroll_to_pinned {
                response.scroll_to_me(Some(egui::Align::Center));
            }
        }
    }
}

fn visible(shapes: Vec<ClippedShape>) -> Vec<ClippedShape> {
    let shown = |clipped: &ClippedShape| {
        let bounds = clipped.shape.visual_bounding_rect();
        bounds.is_positive() && bounds.intersects(clipped.clip_rect)
    };
    shapes.into_iter().filter(shown).collect()
}

fn assert_same_view(windowed: &Frame, full: &Frame) {
    assert_eq!(windowed.shapes, full.shapes);
    assert_eq!(windowed.content, full.content);
    assert_eq!(windowed.offset, full.offset);
    let childless = |node: &Node| {
        let mut node = node.clone();
        node.set_children(Vec::new());
        node
    };
    for (id, node) in &windowed.nodes {
        assert_eq!(childless(node), childless(&full.nodes[id]));
    }
    let (top, bottom) = (full.viewport.top(), full.viewport.bottom());
    let on_screen = |node: &Node| {
        node.bounds()
            .is_some_and(|bounds| bounds.y1 > f64::from(top) && bounds.y0 < f64::from(bottom))
    };
    for (id, node) in &full.nodes {
        assert!(
            !on_screen(node) || windowed.nodes.contains_key(id),
            "{node:?}"
        );
    }
}

/// Runs both variants through the same steps and compares every frame.
struct Pair {
    windowed: List,
    full: List,
}

impl Pair {
    fn new(rows: usize) -> Self {
        Self {
            windowed: List::new(false, rows),
            full: List::new(true, rows),
        }
    }
    fn change(&mut self, change: impl Fn(&mut List)) {
        change(&mut self.windowed);
        change(&mut self.full);
    }
    /// Rows laid out by the windowed list.
    fn step(&self, scroll: Option<f32>, events: &[Event]) -> usize {
        let windowed = self.windowed.frame(scroll, events.to_vec());
        let full = self.full.frame(scroll, events.to_vec());
        assert_same_view(&windowed, &full);
        windowed.laid_out
    }
    fn settle(&self) {
        for _ in 0..3 {
            self.step(None, &[]);
        }
    }
}

/// Rows in the viewport and its margins at about 20 points each, and both ends of the list.
const FEW: usize = 24;

#[test]
fn a_long_list_lays_out_only_the_rows_near_the_viewport_and_looks_the_same() {
    let pair = Pair::new(ROWS);
    let first = pair.step(None, &[]);
    assert!(first >= ROWS, "new content is measured in full: {first}");
    pair.settle();
    let end = pair.full.frame(None, vec![]).content.y - HEIGHT;
    for offset in [0.0, 13.7, 500.0, 1234.5, 3000.0, 2999.0, end, 40.0] {
        let laid_out = pair.step(Some(offset), &[]);
        assert!(laid_out <= FEW, "{laid_out} rows at {offset}");
        let laid_out = pair.step(None, &[]);
        assert!((6..=FEW).contains(&laid_out), "{laid_out} at {offset}");
    }
}

#[test]
fn a_short_list_is_never_windowed() {
    let pair = Pair::new(MIN_ROWS);
    for offset in [0.0, 400.0, 1.0e6] {
        assert_eq!(pair.step(Some(offset), &[]), 0, "no row was windowed");
        let nodes = pair.windowed.frame(None, vec![]).nodes;
        assert_eq!(nodes, pair.full.frame(None, vec![]).nodes);
    }
}

#[test]
fn every_row_stays_while_the_accessibility_tree_is_exported() {
    let (list, full) = (List::new(false, ROWS), List::new(true, ROWS));
    testing::unset_full(&list.ctx);
    for offset in [0.0, 1500.0, 1500.0] {
        let nodes = list.frame(Some(offset), vec![]).nodes;
        assert_eq!(nodes, full.frame(Some(offset), vec![]).nodes);
    }
    // Nobody reads the rows out of sight any more.
    list.ctx.disable_accesskit();
    let mut laid_out = 0;
    for _ in 0..3 {
        testing::take_count(&list.ctx);
        let mut output = list.ctx.run_ui(Default::default(), |ui| {
            let area = ScrollArea::vertical().max_height(HEIGHT);
            area.show(ui, |ui| list.rows(ui));
        });
        output.textures_delta.clear();
        laid_out = testing::take_count(&list.ctx);
    }
    assert!((6..=FEW).contains(&laid_out), "{laid_out}");
}

#[test]
fn new_content_width_and_scale_measure_the_rows_again() {
    let mut pair = Pair::new(ROWS);
    pair.settle();
    for change in [
        (|list| list.revision += 1) as fn(&mut List),
        |list| list.width = 170.0,
        |list| list.rows += 5,
        |list| list.ctx.set_pixels_per_point(1.5),
        |list| {
            list.ctx.all_styles_mut(|style| {
                style.spacing.item_spacing.y += 2.0;
                for font in style.text_styles.values_mut() {
                    font.size += 3.0;
                }
            });
        },
    ] {
        pair.change(change);
        pair.settle();
        let laid_out = pair.step(Some(1500.0), &[]);
        assert!(laid_out <= FEW, "{laid_out}");
    }
}

#[test]
fn a_pinned_row_stays_laid_out_and_its_size_is_forgotten_afterwards() {
    let mut pair = Pair::new(ROWS);
    pair.settle();
    pair.change(|list| list.pinned = Some(90));
    let near = pair.step(Some(0.0), &[]);
    assert!(near <= FEW, "{near}");
    let label = |frame: &Frame, text: &str| {
        let mut nodes = frame.nodes.values();
        nodes.any(|node| node.label() == Some(text))
    };
    assert!(label(&pair.windowed.frame(None, vec![]), "Edit feature"));
    // Deselected while far away: the caption's height must not remain in the scroll range.
    pair.change(|list| list.pinned = None);
    pair.settle();
    assert!(!label(&pair.windowed.frame(None, vec![]), "Edit feature"));
    // Selecting a visible row grows it in the same frame, before the list knows about it.
    pair.change(|list| list.pinned = Some(2));
    pair.settle();
    pair.change(|list| list.pinned = None);
    pair.step(Some(2000.0), &[]);
    pair.settle();
}

#[test]
fn scrolling_to_a_pinned_row_that_is_out_of_sight_still_works() {
    let mut pair = Pair::new(ROWS);
    pair.settle();
    pair.change(|list| {
        list.pinned = Some(120);
        list.scroll_to_pinned = true;
    });
    pair.settle();
    assert!(pair.windowed.frame(None, vec![]).offset > 1000.0);
}

fn key(key: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

#[test]
fn the_keyboard_focus_visits_every_row_in_both_directions() {
    let pair = Pair::new(MIN_ROWS + 6);
    pair.settle();
    let mut visited = std::collections::BTreeSet::new();
    for modifiers in [Modifiers::NONE, Modifiers::SHIFT] {
        for _ in 0..MIN_ROWS + 10 {
            pair.step(None, &[key(Key::Tab, modifiers)]);
            pair.step(None, &[]);
            let focus = |list: &List| list.ctx.memory(|memory| memory.focused());
            let focused = focus(&pair.windowed);
            assert_eq!(focused, focus(&pair.full));
            visited.extend(focused.map(|id| id.value()));
        }
    }
    assert!(visited.len() > MIN_ROWS, "{}", visited.len());
}

#[test]
fn an_editor_with_the_focus_keeps_the_window_and_its_neighbours() {
    let mut pair = Pair::new(ROWS);
    pair.change(|list| list.pinned = Some(4));
    pair.settle();
    let focus = |list: &List| list.ctx.memory(|memory| memory.focused());
    let tab = |modifiers| {
        let laid_out = pair.step(None, &[key(Key::Tab, modifiers)]);
        assert_eq!(focus(&pair.windowed), focus(&pair.full));
        laid_out
    };
    // "above", two buttons in row 0, one each in rows 1 and 3, then two in row 4.
    for _ in 0..7 {
        tab(Modifiers::NONE);
    }
    pair.step(Some(1500.0), &[]);
    let laid_out = pair.step(None, &[]);
    assert!(laid_out <= FEW, "{laid_out}");
    tab(Modifiers::NONE);
    tab(Modifiers::NONE);
    for _ in 0..4 {
        tab(Modifiers::SHIFT);
        pair.step(None, &[]);
        assert_eq!(focus(&pair.windowed), focus(&pair.full));
    }
}
