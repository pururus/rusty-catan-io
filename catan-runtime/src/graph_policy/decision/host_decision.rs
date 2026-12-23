use catan_core::{
    gameplay::{
        game::{
            command::{ChooseRobbedPlayerCommand, DiscardHalfCommand},
            decision::DecisionKind,
            input::{DecisionRequest, DecisionResponse, DecisionToken, PlayerCommand},
            legal,
            output::GameOutput,
        },
        primitives::{player::PlayerId, resource::ResourceSet},
    },
    topology::Hex,
};

use crate::{catanatron::Topology, sync_host::SeatFrame};

use super::{Action, DiscardDraft, FrameKey, GraphError, GraphFrame, mask::native_command};

struct Robbery {
    move_token: DecisionToken,
    hex: Hex,
    victim: PlayerId,
}

/// Per-seat state for applying GraphPolicy actions to a native host.
#[derive(Default)]
pub struct HostDecision {
    topology: Topology,
    sequence: u64,
    robbery: Option<Robbery>,
}

impl HostDecision {
    pub fn respond(
        &mut self,
        frame: &SeatFrame<'_>,
        request: &DecisionRequest,
        mut choose: impl FnMut(&GraphFrame) -> Result<u32, String>,
    ) -> Result<DecisionResponse, String> {
        if request.player_id() != frame.player_id
            || request.player_id() != frame.view.actor
            || request.player_id() != frame.view.private.player_id
            || !matches!(frame.output, GameOutput::DecisionOpened(opened)
                if opened.token() == request.token() && opened.kind() == request.kind())
        {
            return Err("GraphPolicy request does not match the acting seat's view".into());
        }

        let command = self.command(frame, request, &mut choose)?;
        request
            .respond_command(command)
            .ok_or_else(|| format!("GraphPolicy illegal action for {:?}", request.kind()))
    }

    fn command(
        &mut self,
        frame: &SeatFrame<'_>,
        request: &DecisionRequest,
        choose: &mut impl FnMut(&GraphFrame) -> Result<u32, String>,
    ) -> Result<PlayerCommand, String> {
        let kind = request.kind();
        if let DecisionKind::ChooseRobbedPlayer { robber_pos } = kind {
            let targets = legal::legal_rob_targets(&frame.view, robber_pos);
            let victim = if let Some(robbery) = self.robbery.take() {
                if robbery.move_token.player_id != request.player_id()
                    || robbery.move_token.id >= request.id()
                    || robbery.hex != robber_pos
                    || !targets.contains(&robbery.victim)
                {
                    return Err(
                        "GraphPolicy victim request does not match the selected robbery".into(),
                    );
                }
                robbery.victim
            } else {
                // A restored game can already be waiting for a victim.
                let hex = self.topology.tile_id(robber_pos).map_err(graph_error)? as u8;
                let mut graph = self.frame(frame, DecisionKind::MoveRobber, None)?;
                let mut fixed_hex_mask = vec![false; graph.mask.len()];
                for victim in targets {
                    let id = Action::Robber {
                        hex,
                        victim: Some(victim),
                    }
                    .encode()
                    .map_err(graph_error)? as usize;
                    fixed_hex_mask[id] = graph.mask[id];
                }
                graph.mask = fixed_hex_mask;
                if !graph.mask.iter().any(|allowed| *allowed) {
                    return Err("GraphPolicy victim request has no representable targets".into());
                }
                let Action::Robber {
                    victim: Some(victim),
                    ..
                } = Self::pick(&graph, choose)?
                else {
                    return Err("GraphPolicy illegal action for a victim request".into());
                };
                victim
            };
            return Ok(PlayerCommand::ChooseRobbedPlayer(
                ChooseRobbedPlayerCommand(victim),
            ));
        }
        if self.robbery.is_some() {
            return Err("GraphPolicy robbery did not receive its victim request".into());
        }

        if let DecisionKind::DiscardHalf { required } = kind {
            let mut draft = DiscardDraft {
                required,
                selected: ResourceSet::EMPTY,
            };
            while draft.remaining() > 0 {
                let graph = self.frame(frame, kind, Some(draft))?;
                let Action::Discard(resource) = Self::pick(&graph, choose)? else {
                    return Err("GraphPolicy illegal action for a discard request".into());
                };
                draft.selected[resource] += 1;
            }
            return Ok(PlayerCommand::DiscardHalf(DiscardHalfCommand(
                draft.selected,
            )));
        }

        let graph = self.frame(frame, kind, None)?;
        let action = Self::pick(&graph, choose)?;
        let command = native_command(&self.topology, kind, action).map_err(graph_error)?;
        if let Action::Robber { hex, victim } = action {
            let hex = self.topology.tile(hex.into()).map_err(graph_error)?;
            let targets = legal::legal_rob_targets(&frame.view, hex);
            if targets.len() > 1 {
                let victim =
                    victim.ok_or_else(|| "GraphPolicy robbery requires a victim".to_owned())?;
                self.robbery = Some(Robbery {
                    move_token: request.token(),
                    hex,
                    victim,
                });
            }
        }
        Ok(command)
    }

    fn frame(
        &mut self,
        frame: &SeatFrame<'_>,
        kind: DecisionKind,
        discard: Option<DiscardDraft>,
    ) -> Result<GraphFrame, String> {
        let key = FrameKey {
            episode_id: 0,
            decision_seq: self.sequence,
            actor: frame.player_id,
        };
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| "GraphPolicy decision sequence exhausted".to_owned())?;
        GraphFrame::from_context(
            &self.topology,
            key,
            &frame.view,
            kind,
            (frame.turn_owner, frame.turn_number),
            frame.dev_card_used_this_turn,
            discard,
        )
        .map_err(graph_error)
    }

    fn pick(
        graph: &GraphFrame,
        choose: &mut impl FnMut(&GraphFrame) -> Result<u32, String>,
    ) -> Result<Action, String> {
        let action_id = choose(graph)?;
        match graph.masked_action(action_id) {
            Err(GraphError::MaskedAction(_)) => Err(format!(
                "GraphPolicy worker returned illegal action {action_id} for {:?}",
                graph.kind,
            )),
            result => result.map_err(graph_error),
        }
    }
}

fn graph_error(error: impl std::fmt::Debug) -> String {
    format!("GraphPolicy decision error: {error:?}")
}
