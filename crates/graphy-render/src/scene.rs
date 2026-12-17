//! Scene: the derived, renderable view of a [`GraphDescription`].
//!
//! The graph document stays the only mutable model. A scene holds per-node
//! layouts, resolved wires and the spatial index, and is kept current either
//! with [`Scene::rebuild`] or incrementally with [`Scene::apply_changes`]
//! from the [`ChangeSet`] an edit produced. During a drag the editor moves
//! nodes in the scene transiently ([`Scene::set_node_position`]) and commits
//! one command on release.

use std::collections::{HashMap, HashSet};

use graphy::{ChangeSet, GraphChange, GraphDescription};

use crate::geom::{Rect, Vec2};
use crate::layout::{
    LayoutMetrics, NodeLayout, NodeShape, NodeSpec, PinSide, RowContent, RowPosition,
};
use crate::presenter::{CommentPresentation, NodePresentation, PinStyle, Presenter, WireStyle};
use crate::spatial::{Entry, SpatialIndex};
use crate::text::TextMeasure;
use crate::wire::{WireRouting, WireShape};

fn unit(v: Vec2) -> Vec2 {
    let len = v.length();
    if len <= 1e-6 {
        Vec2::new(1.0, 0.0)
    } else {
        v * (1.0 / len)
    }
}

fn smooth_transition(from: Vec2, to: Vec2, start_tangent: Vec2, end_tangent: Vec2) -> WireShape {
    let distance = from.distance(to);
    let handle = (distance * 0.42).min(90.0).max(12.0).min(distance * 0.48);
    WireShape::cubic(
        from,
        from + unit(start_tangent) * handle,
        to - unit(end_tangent) * handle,
        to,
    )
}

/// Label widths are capped so a long name truncates instead of growing the
/// card without bound.
pub const MAX_LABEL_WIDTH: f32 = 150.0;
pub const MAX_TITLE_WIDTH: f32 = 220.0;
/// Gap between a pin label and its inline widget chip.
pub const WIDGET_GAP: f32 = 6.0;
/// Chip height, graph units.
pub const WIDGET_HEIGHT: f32 = 15.0;

/// Distance between neighbouring wires through a zip tie slot, graph units.
pub const TIE_SPACING: f32 = 14.0;
/// How far the tie bar sticks out past the outermost slots.
pub const TIE_MARGIN: f32 = 20.0;
/// Seconds the add-wobble runs for.
const TIE_WOBBLE_TIME: f32 = 0.6;
/// Wobble amplitude start, graph units (quadratic falloff).
const TIE_WOBBLE_AMP: f32 = 11.0;
/// Wobble frequency, radians/second.
const TIE_WOBBLE_FREQ: f32 = 18.0;

#[derive(Clone, Debug)]
pub struct PinInfo {
    pub id: String,
    pub label: String,
    pub style: PinStyle,
    pub connected: bool,
    /// Not shown: a quiet pin nothing is wired to while the graph hides them.
    /// It has no row, no position and no hit area.
    pub hidden: bool,
    /// Inline value chip shown after the label while the input is unconnected.
    pub widget: Option<crate::presenter::PinWidget>,
    /// Measured label width (capped), graph units.
    pub label_width: f32,
}

#[derive(Clone, Debug)]
pub struct SceneNode {
    pub id: String,
    pub pos: Vec2,
    pub presentation: NodePresentation,
    pub layout: NodeLayout,
    pub inputs: Vec<PinInfo>,
    pub outputs: Vec<PinInfo>,
}

impl SceneNode {
    pub fn rect(&self) -> Rect {
        Rect::from_pos_size(self.pos, self.layout.size)
    }

    /// Graph-space pin centre.
    pub fn pin_pos(&self, side: PinSide, index: usize) -> Option<Vec2> {
        if self.pins(side).get(index).is_some_and(|p| p.hidden) {
            return None;
        }
        self.layout.pin(side, index).map(|p| self.pos + p.center)
    }

    pub fn pins(&self, side: PinSide) -> &[PinInfo] {
        match side {
            PinSide::Input => &self.inputs,
            PinSide::Output => &self.outputs,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SceneComment {
    pub text: String,
    pub rect: Rect,
    pub presentation: CommentPresentation,
    /// `false` for profile-supplied sections, which are not document comments.
    pub editable: bool,
}

/// A resolved connection.
#[derive(Clone, Debug)]
pub struct SceneWire {
    /// Index into `GraphDescription::connections` when the scene was built.
    pub connection: usize,
    pub from_node: usize,
    pub from_pin: usize,
    pub to_node: usize,
    pub to_pin: usize,
    pub style: WireStyle,
    pub shape: WireShape,
    /// Additional curve/straight sections when this wire crosses more than
    /// one zip tie.
    pub extra_shapes: Vec<WireShape>,
}

impl SceneWire {
    pub fn shapes(&self) -> impl Iterator<Item = &WireShape> {
        std::iter::once(&self.shape).chain(self.extra_shapes.iter())
    }

    pub fn bounds(&self) -> Rect {
        self.shapes().map(WireShape::bounds).reduce(|a, b| Rect {
            min: Vec2::new(a.min.x.min(b.min.x), a.min.y.min(b.min.y)),
            max: Vec2::new(a.max.x.max(b.max.x), a.max.y.max(b.max.y)),
        }).unwrap_or_else(|| self.shape.bounds())
    }

    pub fn distance_to(&self, p: Vec2) -> f32 {
        self.shapes()
            .map(|shape| shape.distance_to(p))
            .fold(f32::INFINITY, f32::min)
    }
}

/// A resolved zip tie: the wires it clamps and where the bundle runs.
#[derive(Clone, Debug)]
pub struct SceneTie {
    /// Where the tie sits, graph units.
    pub position: Vec2,
    /// Straight wire length through the tie, graph units.
    pub straight_length: f32,
    /// Unit direction the slots spread along (perpendicular to the flow).
    pub axis: Vec2,
    /// Wire indices, in slot order.
    pub members: Vec<usize>,
    /// Seconds of wobble left, and how long since it started.
    pub wobble_left: f32,
    pub wobble_t: f32,
}

impl SceneTie {
    /// The two ends of the visible tie bar (and its hitbox centre line).
    pub fn segment(&self) -> (Vec2, Vec2) {
        let n = self.members.len() as f32;
        let half = (n - 1.0).max(0.0) * 0.5 * TIE_SPACING + TIE_MARGIN;
        (
            self.position - self.axis * half,
            self.position + self.axis * half,
        )
    }

    /// Bounding box of the tie bar, for the spatial index.
    pub fn rect(&self) -> crate::geom::Rect {
        let (a, b) = self.segment();
        crate::geom::Rect::from_corners(a, b)
    }

    /// Where member `slot_i` passes the tie, including any wobble.
    pub fn pass_point(&self, slot_i: usize) -> Vec2 {
        let n = self.members.len();
        let slot = (slot_i as f32 - (n as f32 - 1.0) * 0.5) * TIE_SPACING;
        let wob = if self.wobble_left > 0.0 {
            let fade = (self.wobble_left / TIE_WOBBLE_TIME).clamp(0.0, 1.0);
            TIE_WOBBLE_AMP
                * fade
                * fade
                * (TIE_WOBBLE_FREQ * (TIE_WOBBLE_TIME - self.wobble_left) + slot_i as f32 * 0.9)
                    .sin()
        } else {
            0.0
        };
        self.position + self.axis * (slot + wob)
    }
}

pub struct Scene {
    pub metrics: LayoutMetrics,
    pub nodes: Vec<SceneNode>,
    pub comments: Vec<SceneComment>,
    pub wires: Vec<SceneWire>,
    pub ties: Vec<SceneTie>,
    node_ix: HashMap<String, usize>,
    /// node index -> wires touching it
    adjacency: Vec<Vec<usize>>,
    pub spatial: SpatialIndex,
}

impl Scene {
    pub fn new(metrics: LayoutMetrics) -> Scene {
        Scene {
            metrics,
            nodes: Vec::new(),
            comments: Vec::new(),
            wires: Vec::new(),
            ties: Vec::new(),
            node_ix: HashMap::new(),
            adjacency: Vec::new(),
            spatial: SpatialIndex::default(),
        }
    }

    pub fn node_index(&self, id: &str) -> Option<usize> {
        self.node_ix.get(id).copied()
    }

    pub fn node(&self, id: &str) -> Option<&SceneNode> {
        self.node_index(id).map(|i| &self.nodes[i])
    }

    pub fn wires_of(&self, node: usize) -> &[usize] {
        self.adjacency.get(node).map(Vec::as_slice).unwrap_or(&[])
    }

    // ------------------------------------------------------------------ build

    /// Rebuilds everything from the document. Node draw order is the ids' sort
    /// order, which keeps scenes deterministic across hash-map iteration.
    pub fn rebuild(
        &mut self,
        graph: &GraphDescription,
        presenter: &dyn Presenter,
        measure: &dyn TextMeasure,
    ) {
        let mut ids: Vec<&String> = graph.nodes.keys().collect();
        ids.sort();
        let wired = wired_pins(graph);
        self.nodes = ids
            .iter()
            .map(|id| build_node(&graph.nodes[*id], &self.metrics, presenter, measure, &wired))
            .collect();
        self.node_ix = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), i))
            .collect();
        self.comments = graph
            .comments
            .iter()
            .enumerate()
            .map(|(i, c)| SceneComment {
                text: c.text.clone(),
                rect: Rect::from_pos_size(
                    Vec2::new(c.position.x as f32, c.position.y as f32),
                    Vec2::new(c.size.0 as f32, c.size.1 as f32),
                ),
                presentation: presenter.comment(i, c),
                editable: true,
            })
            .collect();
        let doc_comments = self.comments.len();
        for s in presenter.sections(graph) {
            self.comments.push(SceneComment {
                text: s.title,
                rect: s.rect,
                presentation: CommentPresentation { accent: s.accent },
                editable: false,
            });
        }
        debug_assert!(self.comments[..doc_comments].iter().all(|c| c.editable));
        self.rebuild_wires(graph, presenter);
        self.spatial
            .nodes
            .rebuild(self.nodes.iter().enumerate().map(|(i, n)| Entry {
                index: i,
                rect: n.rect(),
            }));
        self.spatial
            .comments
            .rebuild(self.comments.iter().enumerate().map(|(i, c)| Entry {
                index: i,
                rect: c.rect,
            }));
    }

    /// Resolves connections to pin indices, recomputes wire shapes and the
    /// wire spatial layer. Invalid connections (missing node/pin) are skipped;
    /// the document's invariants report them separately.
    pub fn rebuild_wires(&mut self, graph: &GraphDescription, presenter: &dyn Presenter) {
        self.wires.clear();
        for n in &mut self.nodes {
            for p in n.inputs.iter_mut().chain(n.outputs.iter_mut()) {
                p.connected = false;
            }
        }
        for (ci, c) in graph.connections.iter().enumerate() {
            let (Some(&from_node), Some(&to_node)) = (
                self.node_ix.get(&c.source_node),
                self.node_ix.get(&c.target_node),
            ) else {
                continue;
            };
            let Some(from_pin) = self.nodes[from_node]
                .outputs
                .iter()
                .position(|p| p.id == c.source_pin)
            else {
                continue;
            };
            let Some(to_pin) = self.nodes[to_node]
                .inputs
                .iter()
                .position(|p| p.id == c.target_pin)
            else {
                continue;
            };
            self.nodes[from_node].outputs[from_pin].connected = true;
            self.nodes[to_node].inputs[to_pin].connected = true;
            let style = presenter.wire(c, &self.nodes[from_node].outputs[from_pin].style);
            self.wires.push(SceneWire {
                connection: ci,
                from_node,
                from_pin,
                to_node,
                to_pin,
                style,
                shape: WireShape::bezier(Vec2::ZERO, Vec2::ZERO),
                extra_shapes: Vec::new(),
            });
        }
        self.adjacency = vec![Vec::new(); self.nodes.len()];
        for (wi, w) in self.wires.iter().enumerate() {
            self.adjacency[w.from_node].push(wi);
            if w.to_node != w.from_node {
                self.adjacency[w.to_node].push(wi);
            }
        }
        self.ties.clear();
        self.resolve_ties(graph);
        for wi in 0..self.wires.len() {
            self.reshape_wire(wi);
        }
        self.spatial
            .wires
            .rebuild(self.wires.iter().enumerate().map(|(i, w)| Entry {
                index: i,
                rect: w.bounds().expand(4.0),
            }));
    }

    /// Re-routes one wire: through its zip tie slot when it is in one, else
    /// its plain shape. Returns the expanded bounds for the spatial index.
    fn reshape_wire(&mut self, wi: usize) -> Rect {
        let w = &self.wires[wi];
        let from = self.nodes[w.from_node]
            .pin_pos(PinSide::Output, w.from_pin)
            .unwrap_or_default();
        let to = self.nodes[w.to_node]
            .pin_pos(PinSide::Input, w.to_pin)
            .unwrap_or_default();
        let ties = self.ties_for_wire(wi, from, to);
        let (shape, extra_shapes) = if ties.is_empty() {
            (WireShape::new(w.style.routing, from, to), Vec::new())
        } else {
            let mut shapes = Vec::with_capacity(ties.len() * 2 + 1);
            let flow = unit(to - from);
            let mut cursor = from;
            for (index, (center, length)) in ties.iter().copied().enumerate() {
                let half = length * 0.5;
                let start = center - flow * half;
                let end = center + flow * half;
                let start_tangent = if index == 0 { Vec2::new(1.0, 0.0) } else { flow };
                let transition = match w.style.routing {
                    WireRouting::Bezier => {
                        smooth_transition(cursor, start, start_tangent, flow)
                    }
                    WireRouting::Angular => WireShape::new(WireRouting::Angular, cursor, start),
                };
                shapes.push(transition);
                shapes.push(WireShape::straight(start, end));
                cursor = end;
            }
            shapes.push(match w.style.routing {
                WireRouting::Bezier => {
                    smooth_transition(cursor, to, flow, Vec2::new(1.0, 0.0))
                }
                WireRouting::Angular => WireShape::new(WireRouting::Angular, cursor, to),
            });
            let mut shapes = shapes.into_iter();
            let first = shapes.next().unwrap_or_else(|| WireShape::new(w.style.routing, from, to));
            (first, shapes.collect())
        };
        let bounds = SceneWire {
            connection: w.connection,
            from_node: w.from_node,
            from_pin: w.from_pin,
            to_node: w.to_node,
            to_pin: w.to_pin,
            style: w.style.clone(),
            shape: shape.clone(),
            extra_shapes: extra_shapes.clone(),
        }
        .bounds()
        .expand(4.0);
        self.wires[wi].shape = shape;
        self.wires[wi].extra_shapes = extra_shapes;
        bounds
    }

    /// Tie pass points in wire order. Nearby ties shorten their straight
    /// sections so the transitions do not overlap.
    fn ties_for_wire(&self, wi: usize, from: Vec2, to: Vec2) -> Vec<(Vec2, f32)> {
        let flow = unit(to - from);
        let length = (to - from).length();
        if length <= 1e-3 {
            return Vec::new();
        }
        let mut ties: Vec<(f32, Vec2, f32)> = self
            .ties
            .iter()
            .filter_map(|tie| {
                let slot = tie.members.iter().position(|&member| member == wi)?;
                let point = tie.pass_point(slot);
                let offset = point - from;
                Some((offset.x * flow.x + offset.y * flow.y, point, tie.straight_length.max(0.0)))
            })
            .collect();
        ties.sort_by(|a, b| a.0.total_cmp(&b.0));
        ties.iter()
            .enumerate()
            .map(|(i, (along, point, requested))| {
                let before = if i == 0 { *along } else { *along - ties[i - 1].0 };
                let after = if i + 1 == ties.len() {
                    length - *along
                } else {
                    ties[i + 1].0 - *along
                };
                let allowed = before.min(after).max(0.0) * 0.9;
                (*point, (*requested).min(allowed))
            })
            .collect()
    }

    /// Resolves the document's zip ties to live wire indices (stale edges are
    /// dropped), routes members through their slots and rebuilds the tie
    /// index. Empty ties stay as placeholders so scene indices always match
    /// the document's.
    fn resolve_ties(&mut self, graph: &GraphDescription) {
        self.ties.clear();
        for doc_tie in &graph.zip_ties {
            let mut members: Vec<usize> = doc_tie
                .wires
                .iter()
                .filter_map(|e| {
                    self.wires.iter().position(|w| {
                        graph
                            .connections
                            .get(w.connection)
                            .is_some_and(|c| e.matches(c))
                    })
                })
                .collect();
            members.dedup();
            // The bar runs perpendicular to the members' average flow.
            let mut flow = Vec2::ZERO;
            for &wi in &members {
                let w = &self.wires[wi];
                if let (Some(a), Some(b)) = (
                    self.nodes[w.from_node].pin_pos(PinSide::Output, w.from_pin),
                    self.nodes[w.to_node].pin_pos(PinSide::Input, w.to_pin),
                ) {
                    let d = b - a;
                    if d.length() > 1e-6 {
                        flow = flow + d * (1.0 / d.length());
                    }
                }
            }
            let mut axis = {
                let a = Vec2::new(-flow.y, flow.x);
                let len = a.length();
                if len < 1e-6 {
                    Vec2::new(0.0, 1.0)
                } else {
                    a * (1.0 / len)
                }
            };
            let position = Vec2::new(doc_tie.position.x as f32, doc_tie.position.y as f32);
            // Point the axis so the doc's member order ascends along it.
            if members.len() >= 2 {
                let proj = |t: &SceneTie, wi: usize| {
                    let w = &self.wires[wi];
                    let a = self.nodes[w.from_node]
                        .pin_pos(PinSide::Output, w.from_pin)
                        .unwrap_or_default();
                    let b = self.nodes[w.to_node]
                        .pin_pos(PinSide::Input, w.to_pin)
                        .unwrap_or_default();
                    let mid = (a + b) * 0.5 - t.position;
                    mid.x * t.axis.x + mid.y * t.axis.y
                };
                let t = SceneTie {
                    position,
                    straight_length: doc_tie.straight_length as f32,
                    axis,
                    members: members.clone(),
                    wobble_left: 0.0,
                    wobble_t: 0.0,
                };
                if proj(&t, members[0]) > proj(&t, members[members.len() - 1]) {
                    axis = -axis;
                }
            }
            self.ties.push(SceneTie {
                position,
                straight_length: doc_tie.straight_length as f32,
                axis,
                members,
                wobble_left: 0.0,
                wobble_t: 0.0,
            });
            // Route the members through their slots.
            for slot in 0..self.ties[self.ties.len() - 1].members.len() {
                let wi = self.ties[self.ties.len() - 1].members[slot];
                self.reshape_wire(wi);
            }
        }
        self.spatial
            .ties
            .rebuild(self.ties.iter().enumerate().map(|(i, t)| Entry {
                index: i,
                rect: t.rect().expand(6.0),
            }));
    }

    // ------------------------------------------------------------ incremental

    /// Moves a node in the scene only (drag preview, or applying a
    /// `NodeMoved` change) and updates its wires and index entries.
    pub fn set_node_position(&mut self, index: usize, pos: Vec2) {
        let old = Entry {
            index,
            rect: self.nodes[index].rect(),
        };
        self.nodes[index].pos = pos;
        self.spatial.nodes.update(old, self.nodes[index].rect());
        for wi in self.adjacency[index].clone() {
            let old_bounds = self.wires[wi].bounds().expand(4.0);
            let new_bounds = self.reshape_wire(wi);
            self.spatial.wires.update(
                Entry {
                    index: wi,
                    rect: old_bounds,
                },
                new_bounds,
            );
        }
    }

    pub fn set_comment_rect(&mut self, index: usize, rect: Rect) {
        let old = Entry {
            index,
            rect: self.comments[index].rect,
        };
        self.comments[index].rect = rect;
        self.spatial.comments.update(old, rect);
    }

    /// Moves a tie in the scene only (tie-drag preview) and re-routes its
    /// members; callers commit a `MoveZipTie` change to make it stick.
    pub fn set_zip_tie_position(&mut self, index: usize, pos: Vec2) {
        let old = Entry {
            index,
            rect: self.ties[index].rect().expand(6.0),
        };
        self.ties[index].position = pos;
        for &wi in self.ties[index].members.clone().iter() {
            let old_bounds = self.wires[wi].bounds().expand(4.0);
            let new_bounds = self.reshape_wire(wi);
            self.spatial.wires.update(
                Entry {
                    index: wi,
                    rect: old_bounds,
                },
                new_bounds,
            );
        }
        self.spatial
            .ties
            .update(old, self.ties[index].rect().expand(6.0));
    }

    /// Starts the add-wobble on a tie.
    pub fn start_tie_wobble(&mut self, index: usize) {
        if self.ties.get(index).map_or(true, |t| t.members.is_empty()) {
            return;
        }
        let tie = &mut self.ties[index];
        tie.wobble_left = TIE_WOBBLE_TIME;
        tie.wobble_t = 0.0;
    }

    /// Advances tie wobbles; returns true while anything is still moving.
    pub fn tick_ties(&mut self, dt: f32) -> bool {
        if dt <= 0.0 {
            return false;
        }
        let mut active = false;
        for i in 0..self.ties.len() {
            if self.ties[i].wobble_left > 0.0 {
                active = true;
                self.ties[i].wobble_left = (self.ties[i].wobble_left - dt).max(0.0);
                self.ties[i].wobble_t += dt;
                self.reshuffle_tie(i);
            }
        }
        active
    }

    /// Re-routes one tie's members (wobble animation / drag) and refreshes
    /// the wire index entries.
    fn reshuffle_tie(&mut self, ti: usize) {
        for &wi in self.ties[ti].members.clone().iter() {
            let old_bounds = self.wires[wi].bounds().expand(4.0);
            let new_bounds = self.reshape_wire(wi);
            self.spatial.wires.update(
                Entry {
                    index: wi,
                    rect: old_bounds,
                },
                new_bounds,
            );
        }
    }

    /// Brings the scene in line with the edits in `changes`. Node moves are
    /// applied in place; structural changes relayout the touched nodes and
    /// re-resolve wires; adding or removing a node rebuilds (indices shift).
    pub fn apply_changes(
        &mut self,
        graph: &GraphDescription,
        changes: &ChangeSet,
        presenter: &dyn Presenter,
        measure: &dyn TextMeasure,
    ) {
        let structural = changes.changes.iter().any(|c| {
            matches!(
                c,
                GraphChange::NodeAdded(_) | GraphChange::NodeRemoved { .. }
            )
        });
        // A connection shows or hides the quiet pins at its ends, which relayouts them.
        let rewires = self.metrics.hide_quiet_pins
            && changes.changes.iter().any(|c| {
                matches!(
                    c,
                    GraphChange::ConnectionAdded(_) | GraphChange::ConnectionRemoved(_)
                )
            });
        if structural || rewires || changes.changes.iter().any(|c| !is_incremental(c)) {
            self.rebuild(graph, presenter, measure);
            return;
        }
        let mut wires_dirty = false;
        let mut wobble_tie: Option<usize> = None;
        for change in &changes.changes {
            match change {
                GraphChange::NodeMoved { id, to, .. } => {
                    if let Some(i) = self.node_index(id) {
                        self.set_node_position(i, Vec2::new(to.0 as f32, to.1 as f32));
                    }
                }
                GraphChange::CommentMoved { index, to, .. } => {
                    if let Some(c) = self.comments.get(*index) {
                        let r =
                            Rect::from_pos_size(Vec2::new(to.0 as f32, to.1 as f32), c.rect.size());
                        self.set_comment_rect(*index, r);
                    }
                }
                GraphChange::CommentResized { index, to, .. } => {
                    if let Some(c) = self.comments.get(*index) {
                        let r =
                            Rect::from_pos_size(c.rect.min, Vec2::new(to.0 as f32, to.1 as f32));
                        self.set_comment_rect(*index, r);
                    }
                }
                GraphChange::ConnectionAdded(_) | GraphChange::ConnectionRemoved(_) => {
                    let connection = match change {
                        GraphChange::ConnectionAdded(connection) => connection,
                        GraphChange::ConnectionRemoved(removed) => &removed.connection,
                        _ => unreachable!(),
                    };
                    if let Some(node) = graph.nodes.get(&connection.target_node) {
                        if presenter.node(node).extra_rows.iter().any(|row| {
                            matches!(row.position, RowPosition::AfterUnconnectedInput(index)
                                if node.inputs.get(index).is_some_and(|pin| pin.id == connection.target_pin))
                        }) {
                            self.refresh_node(graph, &node.id, presenter, measure);
                        }
                    }
                    wires_dirty = true;
                }
                GraphChange::ZipTieAdded { index, .. } => {
                    wires_dirty = true;
                    wobble_tie = Some(*index);
                }
                GraphChange::ZipTieMoved { .. } | GraphChange::ZipTieRemoved { .. } => {
                    wires_dirty = true
                }
                GraphChange::ZipTieStraightLengthChanged { .. } => wires_dirty = true,
                GraphChange::PropertySet { node, .. } => {
                    self.refresh_node(graph, node, presenter, measure)
                }
                GraphChange::PinsReplaced { node, .. } => {
                    self.refresh_node(graph, node, presenter, measure);
                    wires_dirty = true;
                }
                _ => {}
            }
        }
        if wires_dirty {
            self.rebuild_wires(graph, presenter);
        }
        if let Some(i) = wobble_tie {
            self.start_tie_wobble(i);
        }
    }

    /// Re-presents and relayouts one node (title/pins/properties changed).
    pub fn refresh_node(
        &mut self,
        graph: &GraphDescription,
        id: &str,
        presenter: &dyn Presenter,
        measure: &dyn TextMeasure,
    ) {
        let (Some(i), Some(node)) = (self.node_index(id), graph.nodes.get(id)) else {
            return;
        };
        let old = Entry {
            index: i,
            rect: self.nodes[i].rect(),
        };
        let was_connected: Vec<(PinSide, String)> = self.nodes[i]
            .inputs
            .iter()
            .filter(|p| p.connected)
            .map(|p| (PinSide::Input, p.id.clone()))
            .chain(
                self.nodes[i]
                    .outputs
                    .iter()
                    .filter(|p| p.connected)
                    .map(|p| (PinSide::Output, p.id.clone())),
            )
            .collect();
        let wired = wired_pins(graph);
        self.nodes[i] = build_node(node, &self.metrics, presenter, measure, &wired);
        for (side, pid) in &was_connected {
            let n = &mut self.nodes[i];
            let list = if *side == PinSide::Input {
                &mut n.inputs
            } else {
                &mut n.outputs
            };
            if let Some(p) = list.iter_mut().find(|p| &p.id == pid) {
                p.connected = true;
            }
        }
        self.spatial.nodes.update(old, self.nodes[i].rect());
        for wi in self.adjacency.get(i).cloned().unwrap_or_default() {
            let old_bounds = self.wires[wi].bounds().expand(4.0);
            let new_bounds = self.reshape_wire(wi);
            self.spatial.wires.update(
                Entry {
                    index: wi,
                    rect: old_bounds,
                },
                new_bounds,
            );
        }
    }

    // ---------------------------------------------------------------- queries

    /// Bounds of every node and comment, if any.
    pub fn bounds(&self) -> Option<Rect> {
        self.nodes
            .iter()
            .map(SceneNode::rect)
            .chain(self.comments.iter().map(|c| c.rect))
            .reduce(|a, b| a.union(&b))
    }

    pub fn nodes_in(&self, rect: Rect) -> Vec<usize> {
        self.spatial.nodes.query(rect, false)
    }

    /// Nodes touched by (`contain == false`) or fully inside (`true`) `rect`.
    pub fn marquee_nodes(&self, rect: Rect, contain: bool) -> Vec<usize> {
        self.spatial
            .nodes
            .query(rect, false)
            .into_iter()
            .filter(|&i| {
                let r = self.nodes[i].rect();
                !contain
                    || (r.min.x >= rect.min.x
                        && r.min.y >= rect.min.y
                        && r.max.x <= rect.max.x
                        && r.max.y <= rect.max.y)
            })
            .collect()
    }
}

fn is_incremental(c: &GraphChange) -> bool {
    matches!(
        c,
        GraphChange::NodeMoved { .. }
            | GraphChange::ConnectionAdded(_)
            | GraphChange::ConnectionRemoved(_)
            | GraphChange::PropertySet { .. }
            | GraphChange::PinsReplaced { .. }
            | GraphChange::ZipTieAdded { .. }
            | GraphChange::ZipTieMoved { .. }
            | GraphChange::ZipTieStraightLengthChanged { .. }
            | GraphChange::ZipTieRemoved { .. },
    )}

/// The pins reached by a connection, distinguished by their side.
fn wired_pins(graph: &GraphDescription) -> HashSet<(&str, &str, PinSide)> {
    graph
        .connections
        .iter()
        .flat_map(|c| {
            [
                (
                    c.source_node.as_str(),
                    c.source_pin.as_str(),
                    PinSide::Output,
                ),
                (
                    c.target_node.as_str(),
                    c.target_pin.as_str(),
                    PinSide::Input,
                ),
            ]
        })
        .collect()
}

fn build_node(
    node: &graphy::NodeInstance,
    m: &LayoutMetrics,
    presenter: &dyn Presenter,
    measure: &dyn TextMeasure,
    wired: &HashSet<(&str, &str, PinSide)>,
) -> SceneNode {
    let mut presentation = presenter.node(node);
    presentation.extra_rows.retain(|row| match row.position {
        RowPosition::AfterUnconnectedInput(index) => node.inputs.get(index).is_some_and(|pin| {
            !wired.contains(&(node.id.as_str(), pin.id.as_str(), PinSide::Input))
        }),
        _ => true,
    });
    let pin_info = |list: &[graphy::PinInstance], side: PinSide| -> Vec<PinInfo> {
        list.iter()
            .map(|p| PinInfo {
                id: p.id.clone(),
                label: presenter.pin_label(node, p, side),
                style: presenter.pin(node, p, side),
                connected: false,
                hidden: m.hide_quiet_pins
                    && presenter.pin_quiet(node, p, side)
                    && !wired.contains(&(node.id.as_str(), p.id.as_str(), side)),
                widget: if side == PinSide::Input {
                    presenter.pin_widget(node, p, side)
                } else {
                    None
                },
                label_width: measure
                    .width(&presenter.pin_label(node, p, side), m.label_font)
                    .min(MAX_LABEL_WIDTH),
            })
            .collect()
    };
    let inputs = pin_info(&node.inputs, PinSide::Input);
    let outputs = pin_info(&node.outputs, PinSide::Output);

    let label_w =
        |p: &PinInfo| p.label_width + p.widget.as_ref().map_or(0.0, |w| WIDGET_GAP + w.width);
    let header_output = presentation.header_output.filter(|h| *h < outputs.len());
    let shown_inputs: Vec<usize> = (0..inputs.len()).filter(|i| !inputs[*i].hidden).collect();
    let shown_outputs: Vec<usize> = (0..outputs.len())
        .filter(|o| Some(*o) != header_output && !outputs[*o].hidden)
        .collect();
    let hidden = inputs.iter().chain(&outputs).filter(|p| p.hidden).count();
    if hidden > 0 && presentation.subtitle.is_none() {
        presentation.subtitle = Some(format!("+{hidden} pins"));
    }
    let spaced = m.space_pins && shown_inputs.len().max(shown_outputs.len()) > 1;
    let (rows, extra_min) = NodeSpec::build_rows_of(
        &shown_inputs,
        &shown_outputs,
        &presentation.extra_rows,
        |c| {
            let h = presenter.row_height(node, c, m);
            // Only a node with several pin rows is spaced: the smallest card is
            // the unit the spacing is measured in, so it must stay that size.
            if spaced && matches!(c, RowContent::Pins { .. }) {
                h.max(m.spaced_row_h())
            } else {
                h
            }
        },
    );
    // Rows carrying the header output's label would double-count; the header
    // output has no label slot.
    let mut output_widths: Vec<f32> = outputs.iter().map(label_w).collect();
    if let Some(h) = header_output {
        output_widths[h] = 0.0;
    }
    let title_width = if presentation.shape == NodeShape::Reroute {
        0.0
    } else {
        measure
            .width(&presentation.title, m.title_font)
            .min(MAX_TITLE_WIDTH)
    };
    let spec = NodeSpec {
        shape: presentation.shape,
        title_width,
        has_icon: presentation.icon.is_some(),
        input_label_widths: inputs.iter().map(label_w).collect(),
        output_label_widths: output_widths,
        header_output,
        rows,
        min_width: presentation.min_width.max(extra_min),
    };
    let layout = NodeLayout::compute(&spec, m);
    SceneNode {
        id: node.id.clone(),
        pos: Vec2::new(node.position.x as f32, node.position.y as f32),
        presentation,
        layout,
        inputs,
        outputs,
    }
}

#[cfg(test)]
mod input_row_tests {
    use super::*;
    use crate::{ExtraRow, FixedAdvance};
    use graphy::contracts::commands::IndexedConnection;
    use graphy::{Connection, ConnectionType, DataType, NodeInstance, Position};

    struct InputPreview;

    impl Presenter for InputPreview {
        fn node(&self, node: &NodeInstance) -> NodePresentation {
            let mut presentation = NodePresentation::card(&node.id, [0.; 4]);
            if node.id == "sample" {
                presentation.extra_rows.push(ExtraRow {
                    position: RowPosition::AfterUnconnectedInput(0),
                    slot: 0,
                    height: 104.,
                    min_width: 220.,
                    width: None,
                });
            }
            presentation
        }
    }

    #[test]
    fn rewiring_removes_and_restores_the_input_preview_row() {
        let kind = DataType::typed("texture");
        let mut sample = NodeInstance::new("sample", "sample", Position::new(0., 0.));
        sample.add_input_pin("texture", kind.clone());
        sample.add_input_pin("uv", DataType::typed("vec2"));
        let mut source = NodeInstance::new("source", "source", Position::new(-300., 0.));
        source.add_output_pin("texture", kind);
        let mut graph = GraphDescription::new("example");
        graph.add_node(sample);
        graph.add_node(source);
        let measure = FixedAdvance::default();
        let mut scene = Scene::new(LayoutMetrics::default());
        scene.rebuild(&graph, &InputPreview, &measure);
        let visible = Rect::around(Vec2::new(0., 0.), 1000.);
        let uv_y = |scene: &Scene| {
            scene
                .node("sample")
                .unwrap()
                .pin_pos(PinSide::Input, 1)
                .unwrap()
                .y
        };
        let expanded = uv_y(&scene);
        assert!(expanded > scene.slot_rects(visible)[0].rect.max.y);

        let connection = Connection::new(
            "source",
            "texture",
            "sample",
            "texture",
            ConnectionType::Data,
        );
        graph.add_connection(connection.clone());
        scene.apply_changes(
            &graph,
            &ChangeSet {
                changes: vec![GraphChange::ConnectionAdded(connection)],
            },
            &InputPreview,
            &measure,
        );
        assert!(scene.slot_rects(visible).is_empty());
        assert!(uv_y(&scene) < expanded);

        let connection = graph.connections.remove(0);
        scene.apply_changes(
            &graph,
            &ChangeSet {
                changes: vec![GraphChange::ConnectionRemoved(IndexedConnection {
                    index: 0,
                    connection,
                })],
            },
            &InputPreview,
            &measure,
        );
        assert_eq!(scene.slot_rects(visible).len(), 1);
        assert_eq!(uv_y(&scene), expanded);
    }
}
