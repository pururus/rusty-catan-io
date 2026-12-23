use catan_core::{
    gameplay::{
        game::{
            command::{ChooseRobbedPlayerCommand, DiscardHalfCommand},
            decision::DecisionKind,
            engine::GameEngine,
            event::{EventTransaction, EventVisibility, GameEvent},
            input::{DecisionRequest, DecisionResponse, PlayerCommand},
            legal,
            output::CommandRejectionReason,
            query::GameQuery,
            view::PlayerDecisionContext,
        },
        primitives::{player::PlayerId, resource::ResourceSet},
    },
    topology::Hex,
};
use serde::{Deserialize, Serialize};

use crate::{
    catanatron::{MappingError, Topology},
    graph_policy::{
        observation::{GraphObservation, GraphSpec},
        session::{EpisodeOutcome, GameSession, SEAT_COUNT, SessionConfig, SessionError},
    },
};

use super::{
    Action, ActionCodecError,
    mask::{legal_mask, native_command},
};

pub const SHAPING_VP: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameKey {
    pub episode_id: u64,
    pub decision_seq: u64,
    pub actor: PlayerId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscardDraft {
    pub required: u16,
    pub selected: ResourceSet,
}

impl DiscardDraft {
    pub fn remaining(self) -> u16 {
        self.required - self.selected.total()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GraphFrame {
    pub key: FrameKey,
    #[serde(skip)]
    pub kind: DecisionKind,
    pub mask: Vec<bool>,
    #[serde(skip)]
    pub discard: Option<DiscardDraft>,
    pub observation: GraphObservation,
}

impl GraphFrame {
    pub(super) fn from_context(
        topology: &Topology,
        key: FrameKey,
        context: &PlayerDecisionContext<'_>,
        kind: DecisionKind,
        (turn_owner, turn_number): (PlayerId, u64),
        dev_card_used: bool,
        discard: Option<DiscardDraft>,
    ) -> Result<Self, GraphError> {
        let mask = legal_mask(topology, context, kind, dev_card_used, discard)?;
        let observation = GraphObservation::from_context(
            topology,
            context,
            kind,
            turn_owner,
            turn_number,
            dev_card_used,
            discard,
        )?;
        Ok(Self {
            key,
            kind,
            mask,
            discard,
            observation,
        })
    }

    pub(super) fn masked_action(&self, action_id: u32) -> Result<Action, GraphError> {
        if !self.mask.get(action_id as usize).copied().unwrap_or(false) {
            return Err(GraphError::MaskedAction(action_id));
        }
        Ok(Action::decode(action_id)?)
    }
}

#[derive(Debug)]
pub struct GraphStep {
    pub acted_key: FrameKey,
    pub action_id: u32,
    /// Ordered events visible to the observer, which defaults to the acting player.
    pub events: Vec<GameEvent>,
    pub native_commands: usize,
    pub rewards: [f32; SEAT_COUNT],
    pub outcome: Option<EpisodeOutcome>,
    pub next_frame: Option<GraphFrame>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    DomesticTradeEnabled,
    UnsupportedDecision(DecisionKind),
    NoFrame,
    StaleFrame {
        supplied: FrameKey,
        current: FrameKey,
    },
    MaskedAction(u32),
    Native(SessionError),
    NativeRejected(CommandRejectionReason),
    Codec(ActionCodecError),
    Topology(MappingError),
    Invariant(&'static str),
}

impl From<SessionError> for GraphError {
    fn from(error: SessionError) -> Self {
        Self::Native(error)
    }
}

impl From<ActionCodecError> for GraphError {
    fn from(error: ActionCodecError) -> Self {
        Self::Codec(error)
    }
}

impl From<MappingError> for GraphError {
    fn from(error: MappingError) -> Self {
        Self::Topology(error)
    }
}

/// Privileged trace for the failed step, kept inside the Rust collector.
#[derive(Debug)]
pub struct GraphFailure {
    pub key: FrameKey,
    pub action_id: u32,
    pub error: GraphError,
    pub commands: Vec<DecisionResponse>,
    pub transactions: Vec<EventTransaction>,
}

#[derive(Default)]
struct PendingTrace {
    commands: Vec<DecisionResponse>,
    transactions: Vec<EventTransaction>,
}

struct CurrentFrame {
    request: DecisionRequest,
    frame: GraphFrame,
}

pub struct GraphSession {
    native: GameSession,
    topology: Topology,
    current: Option<CurrentFrame>,
    failure: Option<Box<GraphFailure>>,
}

impl GraphSession {
    pub fn new(config: SessionConfig) -> Result<Self, GraphError> {
        if config.domestic_trade_enabled {
            return Err(GraphError::DomesticTradeEnabled);
        }
        Self::from_native(GameSession::new(config)?)
    }

    pub fn from_native(native: GameSession) -> Result<Self, GraphError> {
        if native.config().domestic_trade_enabled {
            return Err(GraphError::DomesticTradeEnabled);
        }
        if let Some(failure) = native.failure() {
            return Err(failure.error.clone().into());
        }
        let mut session = Self {
            native,
            topology: Topology::base(),
            current: None,
            failure: None,
        };
        session.current = session.make_frame(0, None)?;
        Ok(session)
    }

    pub fn frame(&self) -> Option<&GraphFrame> {
        self.current.as_ref().map(|current| &current.frame)
    }

    pub fn config(&self) -> &SessionConfig {
        self.native.config()
    }

    pub fn opponent_seed(&self, player: PlayerId) -> Option<u64> {
        self.native.opponent_seed(player)
    }

    pub fn outcome(&self) -> Option<EpisodeOutcome> {
        self.native.outcome()
    }

    pub fn failure(&self) -> Option<&GraphFailure> {
        self.failure.as_deref()
    }

    pub fn topology(&self) -> &Topology {
        &self.topology
    }

    pub fn spec(&self) -> Result<GraphSpec, GraphError> {
        GraphSpec::from_topology(&self.topology)
    }

    pub(crate) fn engine(&self) -> &GameEngine {
        self.native.engine()
    }

    pub(crate) fn decision_context(&self) -> Option<PlayerDecisionContext<'_>> {
        self.native
            .decision_context(self.current.as_ref()?.request.token())
    }

    pub fn step(&mut self, key: FrameKey, action_id: u32) -> Result<GraphStep, GraphError> {
        self.step_for_observer(key, action_id, key.actor)
    }

    fn potentials(&self) -> [f32; SEAT_COUNT] {
        let engine = self.engine();
        let query = GameQuery::new(engine.table(), engine.index());
        let vp: [f32; SEAT_COUNT] = std::array::from_fn(|seat| {
            let player = PlayerId::new(seat as u8);
            f32::from(
                query.count_build_vp(player)
                    + query.count_dev_card_vp(player)
                    + query.award_vp(player),
            )
        });
        let total: f32 = vp.iter().sum();
        vp.map(|own| SHAPING_VP as f32 * (own - (total - own) / (SEAT_COUNT - 1) as f32))
    }

    /// Advances one decision and exposes events visible to the designated seat.
    pub fn step_for_observer(
        &mut self,
        key: FrameKey,
        action_id: u32,
        observer: PlayerId,
    ) -> Result<GraphStep, GraphError> {
        if let Some(failure) = &self.failure {
            return Err(failure.error.clone());
        }
        let current = self.current.as_ref().ok_or(GraphError::NoFrame)?;
        if key != current.frame.key {
            return Err(GraphError::StaleFrame {
                supplied: key,
                current: current.frame.key,
            });
        }
        let action = current.frame.masked_action(action_id)?;
        let before = self.potentials();
        let mut trace = PendingTrace::default();
        let result = self.advance(action, &mut trace);
        if let Err(error) = result {
            self.failure = Some(Box::new(GraphFailure {
                key,
                action_id,
                error: error.clone(),
                commands: trace.commands,
                transactions: trace.transactions,
            }));
            self.current = None;
            return Err(error);
        }

        let outcome = self.outcome();
        let terminal = match outcome {
            Some(EpisodeOutcome::Win(winner)) => std::array::from_fn(|seat| {
                if seat == winner.index() {
                    1.0
                } else {
                    -1.0 / (SEAT_COUNT - 1) as f32
                }
            }),
            _ => [0.0; SEAT_COUNT],
        };
        let after = self.potentials();
        let rewards = std::array::from_fn(|seat| terminal[seat] + (after[seat] - before[seat]));
        let events = trace
            .transactions
            .into_iter()
            .flat_map(|transaction| transaction.events)
            .filter(|event| visible_to(event, observer))
            .collect();
        Ok(GraphStep {
            acted_key: key,
            action_id,
            events,
            native_commands: trace.commands.len(),
            rewards,
            outcome,
            next_frame: self.frame().cloned(),
        })
    }

    fn make_frame(
        &self,
        sequence: u64,
        draft: Option<DiscardDraft>,
    ) -> Result<Option<CurrentFrame>, GraphError> {
        if self.native.outcome().is_some() {
            return Ok(None);
        }
        let requests = self.native.native_requests();
        let [request] = requests.as_slice() else {
            return Err(GraphError::Invariant(
                "GraphPolicy requires exactly one native request",
            ));
        };
        let kind = request.kind();
        let discard = match (kind, draft) {
            (DecisionKind::DiscardHalf { required }, None) => Some(DiscardDraft {
                required,
                selected: ResourceSet::EMPTY,
            }),
            (DecisionKind::DiscardHalf { required }, Some(draft)) if required == draft.required => {
                Some(draft)
            }
            (_, None) => None,
            _ => {
                return Err(GraphError::Invariant(
                    "draft did not retain its discard decision",
                ));
            }
        };
        let context = self
            .native
            .decision_context(request.token())
            .ok_or(GraphError::Invariant("graph request is no longer current"))?;
        let turn = self
            .engine()
            .lifecycle()
            .game()
            .map_or((request.player_id(), 0), |game| {
                (game.turn.get_turn_index(), game.turn.get_turns_played())
            });
        let frame = GraphFrame::from_context(
            &self.topology,
            FrameKey {
                episode_id: self.config().episode_id,
                decision_seq: sequence,
                actor: request.player_id(),
            },
            &context,
            kind,
            turn,
            self.engine().dev_card_used_this_turn(),
            discard,
        )?;
        Ok(Some(CurrentFrame {
            request: request.clone(),
            frame,
        }))
    }

    fn advance(&mut self, action: Action, trace: &mut PendingTrace) -> Result<(), GraphError> {
        let current = self.current.as_ref().ok_or(GraphError::NoFrame)?;
        let sequence = current
            .frame
            .key
            .decision_seq
            .checked_add(1)
            .ok_or(GraphError::Invariant("decision sequence exhausted"))?;
        let request = current.request.clone();
        let command = match action {
            Action::Discard(resource) => {
                let mut draft = current
                    .frame
                    .discard
                    .ok_or(GraphError::Invariant("discard action has no draft"))?;
                draft.selected[resource] += 1;
                if draft.remaining() > 0 {
                    self.current = self.make_frame(sequence, Some(draft))?;
                    return Ok(());
                }
                PlayerCommand::DiscardHalf(DiscardHalfCommand(draft.selected))
            }
            _ => native_command(&self.topology, request.kind(), action)?,
        };
        if let Action::Robber { hex, victim } = action {
            let hex = self.topology.tile(hex.into())?;
            let context = self
                .decision_context()
                .ok_or(GraphError::Invariant("robber actor has no context"))?;
            let targets = legal::legal_rob_targets(&context, hex);
            if !victim.map_or(targets.is_empty(), |victim| targets.contains(&victim)) {
                return Err(GraphError::Invariant(
                    "robber mask does not match the native legal targets",
                ));
            }
            self.submit_native(&request, command, trace)?;
            self.finish_robbery(&request, hex, victim, targets.len() > 1, trace)?;
        } else {
            self.submit_native(&request, command, trace)?;
        }
        self.current = self.make_frame(sequence, None)?;
        Ok(())
    }

    fn finish_robbery(
        &mut self,
        original: &DecisionRequest,
        hex: Hex,
        victim: Option<PlayerId>,
        multiple: bool,
        trace: &mut PendingTrace,
    ) -> Result<(), GraphError> {
        if multiple {
            let requests = self.native.native_requests();
            let [choice] = requests.as_slice() else {
                return Err(GraphError::Invariant(
                    "robber move did not open a single victim request",
                ));
            };
            if choice.kind() != (DecisionKind::ChooseRobbedPlayer { robber_pos: hex })
                || choice.player_id() != original.player_id()
                || choice.token() == original.token()
            {
                return Err(GraphError::Invariant(
                    "victim request does not match the robber move",
                ));
            }
            let victim = victim.ok_or(GraphError::Invariant(
                "multiple victims require a selected victim",
            ))?;
            self.submit_native(
                choice,
                PlayerCommand::ChooseRobbedPlayer(ChooseRobbedPlayerCommand(victim)),
                trace,
            )?;
        }
        let actor = original.player_id();
        let events = trace
            .transactions
            .iter()
            .flat_map(|transaction| &transaction.events);
        let moved = events.clone().filter_map(|event| match event {
            GameEvent::RobberMoved {
                player_id,
                hex,
                robbed_id,
            } => Some((*player_id, *hex, *robbed_id)),
            _ => None,
        });
        let stolen = events.filter_map(|event| match event {
            GameEvent::ResourceStolen {
                player_id,
                robbed_id,
                ..
            } => Some((*player_id, *robbed_id)),
            _ => None,
        });
        if !moved.eq(std::iter::once((actor, hex, victim)))
            || !stolen.eq(victim.map(|victim| (actor, victim)))
        {
            return Err(GraphError::Invariant(
                "native robber events do not match the selected pair",
            ));
        }
        Ok(())
    }

    fn submit_native(
        &mut self,
        request: &DecisionRequest,
        command: PlayerCommand,
        trace: &mut PendingTrace,
    ) -> Result<(), GraphError> {
        let response = DecisionResponse {
            token: request.token(),
            command,
        };
        trace.commands.push(response.clone());
        match self.native.submit_native(response) {
            Ok(step) => {
                trace.transactions.push(step.transaction);
                if let Some(reason) = step.rejection {
                    return Err(GraphError::NativeRejected(reason));
                }
            }
            Err(error) => {
                if let Some(transaction) = self
                    .native
                    .failure()
                    .and_then(|failure| failure.transaction.as_ref())
                {
                    trace.transactions.push(transaction.clone());
                }
                return Err(error.into());
            }
        }
        Ok(())
    }
}

fn visible_to(event: &GameEvent, player: PlayerId) -> bool {
    if let GameEvent::PlayerDiscarded { player_id, .. } = event {
        return *player_id == player;
    }
    match EventVisibility::for_event(event) {
        EventVisibility::Public => true,
        EventVisibility::PrivateTo(recipients) => recipients.contains(&player),
        EventVisibility::OmniscientOnly => false,
    }
}
