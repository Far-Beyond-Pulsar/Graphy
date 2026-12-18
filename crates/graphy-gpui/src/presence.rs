//! Seeing each other on one graph: what a participant selects, drags and
//! points at, as data one canvas gives and another draws.

use graphy_render::{PinSide, Vec2};
use serde::{Deserialize, Serialize};

/// Most nodes one participant shows as selected or moving.
const MAX_ITEMS: usize = 128;

/// What one participant is doing on a canvas. Positions are graph units.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CanvasPresence {
    pub selected_nodes: Vec<String>,
    /// Comment ids.
    pub selected_comments: Vec<String>,
    /// Where the pointer is, or was last.
    pub cursor: Option<[f32; 2]>,
    /// Nodes being dragged, at the places they have been dragged to.
    pub moving: Vec<(String, [f32; 2])>,
    /// A connection being pulled out of a pin.
    pub wire: Option<WireDrag>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireDrag {
    pub node: String,
    pub pin: usize,
    pub output: bool,
    pub to: [f32; 2],
}

impl CanvasPresence {
    pub(crate) fn bounded(mut self) -> Self {
        self.selected_nodes.truncate(MAX_ITEMS);
        self.selected_comments.truncate(MAX_ITEMS);
        self.moving.truncate(MAX_ITEMS);
        self
    }
}

/// Another participant, to draw on the canvas.
#[derive(Clone, Debug, PartialEq)]
pub struct RemotePresence {
    pub name: String,
    /// `0x00RRGGBB`.
    pub color: u32,
    pub state: CanvasPresence,
}

pub(crate) fn point(v: Vec2) -> [f32; 2] {
    [v.x, v.y]
}

pub(crate) fn side(output: bool) -> PinSide {
    if output {
        PinSide::Output
    } else {
        PinSide::Input
    }
}
