//! Human-visible GraphPolicy observations on the canonical board topology.

use catan_core::gameplay::{
    game::{
        decision::DecisionKind,
        engine::GameEngine,
        view::{
            PlayerDecisionContext, PublicBankDevCards, PublicBankResources, PublicPlayerResources,
        },
    },
    primitives::{
        PortKind, Tile, bank::DeckFullnessLevel, build::EstablishmentType, dev_card::UsableDevCard,
        player::PlayerId,
    },
};
use serde::Serialize;

use crate::catanatron::{RESOURCES, Topology, resource_id};

use super::decision::{
    ACTION_HEADS, ActionHeadRange, DiscardDraft, EDGE_COUNT, GraphError, HEX_COUNT, NODE_COUNT,
};
use super::session::{SEAT_COUNT, SEED_VERSION};

pub const OBSERVATION_VERSION: u32 = 1;
pub const TOPOLOGY_VERSION: u32 = 1;
const NODE_FEATURES: usize = 13;
const EDGE_FEATURES: usize = 4;
const HEX_FEATURES: usize = 17;
const GLOBAL_FEATURES: usize = 103;
pub const FEATURE_SIZES: [usize; 4] = [NODE_FEATURES, EDGE_FEATURES, HEX_FEATURES, GLOBAL_FEATURES];
const DEVELOPMENT_CARDS: [UsableDevCard; 4] = [
    UsableDevCard::Knight,
    UsableDevCard::YearOfPlenty,
    UsableDevCard::Monopoly,
    UsableDevCard::RoadBuild,
];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GraphObservation {
    pub nodes: Vec<[f32; NODE_FEATURES]>,
    pub edges: Vec<[f32; EDGE_FEATURES]>,
    pub hexes: Vec<[f32; HEX_FEATURES]>,
    pub global: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GraphTopology {
    pub edge_nodes: Vec<[i32; 2]>,
    pub hex_nodes: Vec<[i32; 6]>,
    pub hex_edges: Vec<[i32; 6]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GraphSpec {
    pub topology_version: u32,
    pub observation_version: u32,
    pub action_version: u32,
    pub topology: GraphTopology,
    pub feature_sizes: [usize; 4],
    pub action_heads: [ActionHeadRange; ACTION_HEADS.len()],
}

#[derive(Serialize)]
struct RemoteSpec {
    #[serde(flatten)]
    graph: GraphSpec,
    rules_version: u32,
    seed_version: u32,
    seat_count: usize,
    visibility: &'static str,
    domestic_trade_enabled: bool,
    max_turns: Option<u64>,
    max_invalid_actions: Option<u64>,
}

/// Validates the actual host's board and rules before reporting its checkpoint profile.
pub fn remote_spec(
    engine: &GameEngine,
    max_turns: Option<u64>,
    max_invalid_actions: Option<u64>,
) -> Result<impl Serialize, String> {
    let table = engine.table();
    let board = &table.board;
    if engine.domestic_trade_enabled() {
        return Err("GraphPolicy v1 requires domestic_trade_enabled=false".into());
    }
    let topology = Topology::base();
    if table.players.count() != SEAT_COUNT
        || board.n_players != SEAT_COUNT
        || board.arrangement.len() != HEX_COUNT
        || board
            .arrangement
            .hex_enum_iter()
            .any(|(hex, tile)| topology.tile_id(hex).is_err() || matches!(tile, Tile::River { .. }))
    {
        return Err("GraphPolicy v1 requires the four-player base board".into());
    }
    Ok(RemoteSpec {
        graph: GraphSpec::from_topology(&topology).map_err(|error| format!("{error:?}"))?,
        rules_version: 1,
        seed_version: SEED_VERSION,
        seat_count: SEAT_COUNT,
        visibility: "human",
        domestic_trade_enabled: engine.domestic_trade_enabled(),
        max_turns,
        max_invalid_actions,
    })
}

impl GraphSpec {
    /// Returns the static GraphPolicy specification for the standard board.
    pub fn base() -> Result<Self, GraphError> {
        Self::from_topology(&Topology::base())
    }

    pub(super) fn from_topology(topology: &Topology) -> Result<Self, GraphError> {
        let mut edge_nodes = Vec::with_capacity(EDGE_COUNT);
        for id in 0..EDGE_COUNT {
            let (left, right) = topology.edge_nodes(id)?;
            edge_nodes.push([left as i32, right as i32]);
        }
        let mut hex_nodes = Vec::with_capacity(HEX_COUNT);
        let mut hex_edges = Vec::with_capacity(HEX_COUNT);
        for id in 0..HEX_COUNT {
            let hex = topology.tile(id)?;
            let mut nodes = [0; 6];
            let mut edges = [0; 6];
            for (slot, (vertex, path)) in hex
                .vertices_arr()
                .into_iter()
                .zip(hex.paths_arr())
                .enumerate()
            {
                nodes[slot] = topology.node_id(vertex)? as i32;
                edges[slot] = topology.edge_id(path)? as i32;
            }
            nodes.sort_unstable();
            edges.sort_unstable();
            hex_nodes.push(nodes);
            hex_edges.push(edges);
        }
        Ok(Self {
            topology_version: TOPOLOGY_VERSION,
            observation_version: OBSERVATION_VERSION,
            action_version: super::decision::ACTION_VERSION,
            topology: GraphTopology {
                edge_nodes,
                hex_nodes,
                hex_edges,
            },
            feature_sizes: FEATURE_SIZES,
            action_heads: ACTION_HEADS,
        })
    }
}

impl GraphObservation {
    pub(super) fn from_context(
        topology: &Topology,
        context: &PlayerDecisionContext<'_>,
        phase: DecisionKind,
        turn_owner: PlayerId,
        turn_number: u64,
        dev_card_used: bool,
        discard: Option<DiscardDraft>,
    ) -> Result<Self, GraphError> {
        let public = &context.public;
        let mut nodes = vec![[0.0; NODE_FEATURES]; NODE_COUNT];
        let mut edges = vec![[0.0; EDGE_FEATURES]; EDGE_COUNT];
        for (owner, buildings) in public.builds.players_indexed() {
            for building in buildings.establishments.iter() {
                let row = &mut nodes[topology.node_id(building.vtx)?];
                row[owner.index()] = 1.0;
                row[if building.stage == EstablishmentType::Settlement {
                    4
                } else {
                    5
                }] = 1.0;
            }
            for road in buildings.roads.iter() {
                edges[topology.edge_id(road.path)?][owner.index()] = 1.0;
            }
        }
        for (&node, &port) in public.board.ports_intersection() {
            let column = match port {
                PortKind::Universal => 6,
                PortKind::Special(resource) => 7 + resource_id(resource),
            };
            nodes[topology.node_id(node)?][column] = 1.0;
        }
        if let DecisionKind::InitialRoad { settlement } = phase {
            nodes[topology.node_id(settlement)?][12] = 1.0;
        }

        let mut hexes = vec![[0.0; HEX_FEATURES]; HEX_COUNT];
        for (hex, tile) in public.board.arrangement.hex_enum_iter() {
            let row = &mut hexes[topology.tile_id(hex)?];
            match tile {
                Tile::Desert => row[5] = 1.0,
                Tile::Resource { resource, number } => {
                    row[resource_id(resource)] = 1.0;
                    let number = usize::from(u8::from(number));
                    row[6 + number - 2 - usize::from(number > 7)] = 1.0;
                }
                Tile::River { .. } => {
                    return Err(GraphError::Invariant(
                        "GraphPolicy v1 requires base terrain",
                    ));
                }
            }
            row[16] = f32::from(u8::from(hex == public.board_state.robber_pos));
        }

        let mut global = vec![0.0; GLOBAL_FEATURES];
        global[phase_index(phase)?] = 1.0;
        global[8 + context.actor.index()] = 1.0;
        global[12 + turn_owner.index()] = 1.0;
        global[16] = turn_number as f32;
        global[17] = f32::from(u8::from(dev_card_used));
        let private = context.private;
        for (id, resource) in RESOURCES.into_iter().enumerate() {
            global[18 + id] = f32::from(private.resources[resource]);
        }
        for (id, card) in DEVELOPMENT_CARDS.into_iter().enumerate() {
            global[23 + id] = f32::from(private.dev_cards.active[card]);
            global[27 + id] = f32::from(private.dev_cards.queued[card]);
        }
        global[31] = f32::from(private.dev_cards.victory_pts);
        for player in &public.players {
            let start = 32 + 8 * player.player_id.index();
            let PublicPlayerResources::Total(resources) = player.resources else {
                return Err(GraphError::Invariant(
                    "GraphPolicy v1 requires Human visibility",
                ));
            };
            global[start] = f32::from(resources);
            global[start + 1] = f32::from(player.dev_cards.queued);
            global[start + 2] = f32::from(player.dev_cards.active);
            for (id, card) in DEVELOPMENT_CARDS.into_iter().enumerate() {
                global[start + 3 + id] = f32::from(player.dev_cards.played[card]);
            }
            global[start + 7] = f32::from(player.longest_road_length);
        }
        if let Some(owner) = public.longest_road_owner {
            global[64 + owner.index()] = 1.0;
        }
        if let Some(owner) = public.largest_army_owner {
            global[68 + owner.index()] = 1.0;
        }
        let (PublicBankResources::Approx(bank), PublicBankDevCards::Approx(deck)) =
            (&public.bank.resources, &public.bank.dev_cards)
        else {
            return Err(GraphError::Invariant(
                "GraphPolicy v1 requires Human visibility",
            ));
        };
        for (id, resource) in RESOURCES.into_iter().enumerate() {
            global[72 + 4 * id + fullness_index(bank[resource])] = 1.0;
        }
        global[92 + fullness_index(*deck)] = 1.0;
        if let Some(draft) = discard {
            global[96] = f32::from(draft.required);
            global[97] = f32::from(draft.remaining());
            for (id, resource) in RESOURCES.into_iter().enumerate() {
                global[98 + id] = f32::from(draft.selected[resource]);
            }
        }
        Ok(Self {
            nodes,
            edges,
            hexes,
            global,
        })
    }
}

fn phase_index(phase: DecisionKind) -> Result<usize, GraphError> {
    Ok(match phase {
        DecisionKind::InitialSettlement => 0,
        DecisionKind::InitialRoad { .. } => 1,
        DecisionKind::InitCommand => 2,
        DecisionKind::PostDiceCommand => 3,
        DecisionKind::PostDevCardCommand => 4,
        DecisionKind::RegularCommand => 5,
        DecisionKind::MoveRobber => 6,
        DecisionKind::DiscardHalf { .. } => 7,
        _ => return Err(GraphError::UnsupportedDecision(phase)),
    })
}

fn fullness_index(level: DeckFullnessLevel) -> usize {
    match level {
        DeckFullnessLevel::Empty => 0,
        DeckFullnessLevel::Low => 1,
        DeckFullnessLevel::Medium => 2,
        DeckFullnessLevel::High => 3,
    }
}

#[cfg(test)]
mod tests;
