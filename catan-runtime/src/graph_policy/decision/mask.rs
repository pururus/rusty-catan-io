use catan_core::gameplay::{
    game::{
        command::{
            InitCommand, MoveRobberCommand, PostDevCardCommand, PostDiceCommand, RegularCommand,
        },
        decision::DecisionKind,
        input::PlayerCommand,
        legal,
        view::PlayerDecisionContext,
    },
    primitives::{
        build::{Build, Establishment, EstablishmentType, Road},
        dev_card::DevCardUsage,
    },
};

use crate::catanatron::{RESOURCES, Topology, resource_id};

use super::{ACTION_COUNT, Action, DiscardDraft, GraphError};

pub(super) fn legal_mask(
    topology: &Topology,
    context: &PlayerDecisionContext<'_>,
    kind: DecisionKind,
    dev_card_used: bool,
    discard: Option<DiscardDraft>,
) -> Result<Vec<bool>, GraphError> {
    let mut mask = vec![false; ACTION_COUNT as usize];
    let mut allow = |action: Action| -> Result<(), GraphError> {
        mask[action.encode()? as usize] = true;
        Ok(())
    };

    match kind {
        DecisionKind::InitialSettlement => {
            for placement in legal::legal_initial_placements(context) {
                allow(Action::Settlement(
                    topology.node_id(placement.settlement_pos())? as u8,
                ))?;
            }
        }
        DecisionKind::InitialRoad { settlement } => {
            for path in legal::legal_initial_roads(context, settlement) {
                allow(Action::Road(topology.edge_id(path)? as u8))?;
            }
        }
        DecisionKind::InitCommand | DecisionKind::PostDevCardCommand => allow(Action::RollDice)?,
        DecisionKind::PostDiceCommand | DecisionKind::RegularCommand => {
            for command in legal::legal_regular_actions_iter(context) {
                allow(regular_action(topology, command)?)?;
            }
        }
        DecisionKind::MoveRobber => {
            for hex in context.public.board.arrangement.hex_iter() {
                if hex == context.public.board_state.robber_pos {
                    continue;
                }
                let hex_id = topology.tile_id(hex)? as u8;
                let targets = legal::legal_rob_targets(context, hex);
                if targets.is_empty() {
                    allow(Action::Robber {
                        hex: hex_id,
                        victim: None,
                    })?;
                }
                for victim in targets {
                    allow(Action::Robber {
                        hex: hex_id,
                        victim: Some(victim),
                    })?;
                }
            }
        }
        DecisionKind::DiscardHalf { .. } => {
            let draft = discard.ok_or(GraphError::Invariant("discard request has no draft"))?;
            for resource in RESOURCES {
                if draft.selected[resource] < context.private.resources[resource] {
                    allow(Action::Discard(resource))?;
                }
            }
        }
        _ => return Err(GraphError::UnsupportedDecision(kind)),
    }

    if matches!(
        kind,
        DecisionKind::InitCommand | DecisionKind::PostDiceCommand | DecisionKind::RegularCommand
    ) && !dev_card_used
    {
        let mut has_road_pairs = false;
        for usage in legal::legal_dev_card_usages_iter(context) {
            has_road_pairs |= matches!(usage, DevCardUsage::RoadBuild(_));
            allow(dev_card_action(topology, usage)?)?;
        }
        if has_road_pairs {
            for winning_road in legal::legal_winning_first_roads(context) {
                allow(Action::RoadBuildOne(topology.edge_id(winning_road)? as u8))?;
            }
        }
    }

    if !mask.iter().any(|allowed| *allowed) {
        return Err(GraphError::Invariant(
            "open request has no representable legal actions",
        ));
    }
    Ok(mask)
}

fn regular_action(topology: &Topology, command: RegularCommand) -> Result<Action, GraphError> {
    Ok(match command {
        RegularCommand::EndMove => Action::EndTurn,
        RegularCommand::BuyDevCard => Action::BuyDevCard,
        RegularCommand::TradeWithBank(trade) => Action::BankTrade(trade),
        RegularCommand::Build(Build::Road(road)) => {
            Action::Road(topology.edge_id(road.path)? as u8)
        }
        RegularCommand::Build(Build::Establishment(piece)) => {
            let id = topology.node_id(piece.vtx)? as u8;
            match piece.stage {
                EstablishmentType::Settlement => Action::Settlement(id),
                EstablishmentType::City => Action::City(id),
            }
        }
        RegularCommand::UseDevCard(usage) => return dev_card_action(topology, usage),
        RegularCommand::OfferTrade(_) => {
            return Err(GraphError::Invariant(
                "domestic proposal in regular action mask",
            ));
        }
    })
}

fn dev_card_action(topology: &Topology, usage: DevCardUsage) -> Result<Action, GraphError> {
    Ok(match usage {
        DevCardUsage::Knight { rob_hex, robbed_id } => Action::Knight {
            hex: topology.tile_id(rob_hex)? as u8,
            victim: robbed_id,
        },
        DevCardUsage::Monopoly(resource) => Action::Monopoly(resource),
        DevCardUsage::YearOfPlenty([first, second]) => {
            if resource_id(first) <= resource_id(second) {
                Action::YearOfPlenty(first, second)
            } else {
                Action::YearOfPlenty(second, first)
            }
        }
        DevCardUsage::YearOfPlentyOne(resource) => Action::YearOfPlentyOne(resource),
        DevCardUsage::RoadBuildSkip => Action::RoadBuildSkip,
        DevCardUsage::RoadBuildOne(edge) => Action::RoadBuildOne(topology.edge_id(edge)? as u8),
        DevCardUsage::RoadBuild([first, second]) => Action::RoadBuildPair(
            topology.edge_id(first)? as u8,
            topology.edge_id(second)? as u8,
        ),
    })
}

pub(super) fn native_command(
    topology: &Topology,
    kind: DecisionKind,
    action: Action,
) -> Result<PlayerCommand, GraphError> {
    let command = match (kind, action) {
        (DecisionKind::InitialSettlement, Action::Settlement(node)) => {
            PlayerCommand::InitialSettlement(topology.node(node.into())?)
        }
        (DecisionKind::InitialRoad { .. }, Action::Road(edge)) => {
            PlayerCommand::InitialRoad(topology.edge(edge.into())?)
        }
        (DecisionKind::InitCommand, Action::RollDice) => {
            PlayerCommand::InitCommand(InitCommand::RollDice)
        }
        (DecisionKind::PostDevCardCommand, Action::RollDice) => {
            PlayerCommand::PostDevCard(PostDevCardCommand::RollDice)
        }
        (DecisionKind::MoveRobber, Action::Robber { hex, .. }) => {
            PlayerCommand::MoveRobber(MoveRobberCommand(topology.tile(hex.into())?))
        }
        (kind, action) => {
            let regular = match action {
                Action::EndTurn => RegularCommand::EndMove,
                Action::BuyDevCard => RegularCommand::BuyDevCard,
                Action::BankTrade(trade) => RegularCommand::TradeWithBank(trade),
                Action::Road(edge) => RegularCommand::Build(Build::Road(Road {
                    path: topology.edge(edge.into())?,
                })),
                Action::Settlement(node) | Action::City(node) => {
                    RegularCommand::Build(Build::Establishment(Establishment {
                        vtx: topology.node(node.into())?,
                        stage: if matches!(action, Action::City(_)) {
                            EstablishmentType::City
                        } else {
                            EstablishmentType::Settlement
                        },
                    }))
                }
                _ => return native_dev_card(topology, kind, action),
            };
            match kind {
                DecisionKind::PostDiceCommand => {
                    PlayerCommand::PostDice(PostDiceCommand::RegularCommand(regular))
                }
                DecisionKind::RegularCommand => PlayerCommand::Regular(regular),
                _ => {
                    return Err(GraphError::Invariant(
                        "regular action in an incompatible decision",
                    ));
                }
            }
        }
    };
    Ok(command)
}

fn native_dev_card(
    topology: &Topology,
    kind: DecisionKind,
    action: Action,
) -> Result<PlayerCommand, GraphError> {
    let usage = match action {
        Action::Knight { hex, victim } => DevCardUsage::Knight {
            rob_hex: topology.tile(hex.into())?,
            robbed_id: victim,
        },
        Action::Monopoly(resource) => DevCardUsage::Monopoly(resource),
        Action::YearOfPlenty(first, second) => DevCardUsage::YearOfPlenty([first, second]),
        Action::YearOfPlentyOne(resource) => DevCardUsage::YearOfPlentyOne(resource),
        Action::RoadBuildSkip => DevCardUsage::RoadBuildSkip,
        Action::RoadBuildOne(edge) => DevCardUsage::RoadBuildOne(topology.edge(edge.into())?),
        Action::RoadBuildPair(first, second) => {
            DevCardUsage::RoadBuild([topology.edge(first.into())?, topology.edge(second.into())?])
        }
        _ => return Err(GraphError::Invariant("graph action has no native command")),
    };
    Ok(match kind {
        DecisionKind::InitCommand => PlayerCommand::InitCommand(InitCommand::UseDevCard(usage)),
        DecisionKind::PostDiceCommand => {
            PlayerCommand::PostDice(PostDiceCommand::UseDevCard(usage))
        }
        DecisionKind::RegularCommand => PlayerCommand::Regular(RegularCommand::UseDevCard(usage)),
        _ => {
            return Err(GraphError::Invariant(
                "development card in an incompatible decision",
            ));
        }
    })
}
