//! Trusted Rust interface for driving one native match one decision at a time.

use catan_bots::bot::BotPolicy;
use catan_core::gameplay::{
    field::{layout::random_arrangement, primitives::BoardArrangement, state::FieldBuildParam},
    game::{
        engine::{EngineError, GameEngine},
        event::{EventTransaction, GameEvent},
        input::{DecisionRequest, DecisionResponse, DecisionToken, PlayerCommand},
        output::CommandRejectionReason,
        run::{DEFAULT_MAX_INVALID_ACTIONS, DEFAULT_MAX_TURNS, GameResult, RunOptions},
        state::{SetupGameOptions, SetupGameState},
        view::{
            ContextFactory, CountingMode, PlayerDecisionContext, SearchFactory, VisibilityConfig,
        },
    },
    primitives::player::PlayerId,
    random::GameRandom,
};
use rand::{SeedableRng, rngs::SmallRng};

pub const SEAT_COUNT: usize = 4;
const HEX_COUNT: usize = 19;
pub const SEED_VERSION: u32 = 1;
const VISIBILITY: VisibilityConfig = VisibilityConfig {
    player_mode: CountingMode::Human,
    spectator_mode: CountingMode::Human,
};

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub episode_id: u64,
    pub seed: u64,
    pub max_turns: Option<u64>,
    pub max_invalid_actions: Option<u64>,
    pub domestic_trade_enabled: bool,
    pub arrangement: Option<BoardArrangement>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            episode_id: 0,
            seed: 0,
            max_turns: Some(DEFAULT_MAX_TURNS),
            max_invalid_actions: Some(DEFAULT_MAX_INVALID_ACTIONS),
            domestic_trade_enabled: true,
            arrangement: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeOutcome {
    Win(PlayerId),
    LimitReached { turns: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    Layout(String),
    UnsupportedBoard { players: usize, hexes: usize },
    TradeProfileMismatch { configured: bool, actual: bool },
    StaleDecision(DecisionToken),
    GameFinished(EpisodeOutcome),
    Interrupted { reason: String },
    Engine(EngineError),
    NoDecision,
}

/// This data may contain private game events and must stay on the Rust side.
#[derive(Debug)]
pub struct NativeStep {
    pub transaction: EventTransaction,
    pub rejection: Option<CommandRejectionReason>,
    pub outcome: Option<EpisodeOutcome>,
}

/// Diagnostics from the first fatal error. Native responses and events are privileged.
#[derive(Debug)]
pub struct NativeFailure {
    pub error: SessionError,
    pub response: DecisionResponse,
    pub transaction: Option<EventTransaction>,
}

pub struct GameSession {
    config: SessionConfig,
    engine: GameEngine,
    start_transaction: Option<EventTransaction>,
    failure: Option<Box<NativeFailure>>,
}

impl GameSession {
    pub fn new(config: SessionConfig) -> Result<Self, SessionError> {
        let deck = GameRandom::seeded(stream_seed(config.seed, 1));
        let engine = GameRandom::seeded(stream_seed(config.seed, 2));
        Self::with_random(config, deck, engine)
    }

    /// Supplies custom Rust providers for the development deck and engine randomness.
    pub fn with_random(
        config: SessionConfig,
        setup_random: GameRandom,
        engine_random: GameRandom,
    ) -> Result<Self, SessionError> {
        let arrangement = match &config.arrangement {
            Some(arrangement) => arrangement.clone(),
            None => {
                let mut rng = SmallRng::seed_from_u64(stream_seed(config.seed, 0));
                random_arrangement(&mut rng)
                    .map_err(|error| SessionError::Layout(error.to_string()))?
            }
        };
        check_topology(SEAT_COUNT, arrangement.len())?;
        let init = SetupGameState::new_with_options(
            FieldBuildParam {
                n_players: SEAT_COUNT,
                arrangement,
            },
            SetupGameOptions {
                random: setup_random,
            },
        );
        let options = RunOptions {
            max_turns: config.max_turns,
            max_invalid_actions: config.max_invalid_actions,
            domestic_trade_enabled: Some(config.domestic_trade_enabled),
            random: engine_random,
        };
        Self::from_engine(config, GameEngine::from_init(init, options))
    }

    /// Adopts a trusted Rust fixture with its existing rules and random providers.
    /// The caller supplies the fixture's seed and actual limits in `config`.
    pub fn from_engine(
        mut config: SessionConfig,
        mut engine: GameEngine,
    ) -> Result<Self, SessionError> {
        let table = engine.table();
        let board = &table.board;
        check_topology(board.n_players, board.arrangement.len())?;
        check_topology(table.players.count(), board.arrangement.len())?;
        let actual = engine.domestic_trade_enabled();
        if actual != config.domestic_trade_enabled {
            return Err(SessionError::TradeProfileMismatch {
                configured: config.domestic_trade_enabled,
                actual,
            });
        }
        config.arrangement = Some(board.arrangement.clone());
        let start_transaction = if engine.is_started() {
            None
        } else {
            Some(engine.start().map_err(SessionError::Engine)?)
        };
        check_can_continue(&engine)?;
        Ok(Self {
            config,
            engine,
            start_transaction,
            failure: None,
        })
    }

    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    pub fn start_transaction(&self) -> Option<&EventTransaction> {
        self.start_transaction.as_ref()
    }

    pub fn opponent_seed(&self, player: PlayerId) -> Option<u64> {
        (player.index() < SEAT_COUNT)
            .then(|| stream_seed(self.config.seed, 3 + u64::from(player.get())))
    }

    /// Includes every open request, even reusable trade tokens. Only valid while this session runs.
    pub fn native_requests(&self) -> Vec<DecisionRequest> {
        if self.failure.is_some() {
            return Vec::new();
        }
        let mut requests: Vec<_> = self
            .engine
            .pending_decisions()
            .map(DecisionRequest::from_open_decision)
            .collect();
        requests.sort_unstable_by_key(DecisionRequest::id);
        requests
    }

    pub fn outcome(&self) -> Option<EpisodeOutcome> {
        match self.engine.result()? {
            GameResult::Win(winner) => Some(EpisodeOutcome::Win(*winner)),
            GameResult::LimitReached { turns } => {
                Some(EpisodeOutcome::LimitReached { turns: *turns })
            }
            GameResult::Interrupted { .. } => None,
        }
    }

    pub fn failure(&self) -> Option<&NativeFailure> {
        self.failure.as_deref()
    }

    pub fn submit_native(
        &mut self,
        response: DecisionResponse,
    ) -> Result<NativeStep, SessionError> {
        if let Some(failure) = &self.failure {
            return Err(failure.error.clone());
        }
        if let Some(outcome) = self.outcome() {
            return Err(SessionError::GameFinished(outcome));
        }
        if !self.is_current(response.token) {
            return Err(SessionError::StaleDecision(response.token));
        }
        let transaction = match self.engine.submit(response.clone()) {
            Ok(transaction) => transaction,
            Err(error) => return self.fail(SessionError::Engine(error), response, None),
        };
        if let Err(error) = check_can_continue(&self.engine) {
            return self.fail(error, response, Some(transaction));
        }
        let rejection = transaction.events.iter().find_map(|event| match event {
            GameEvent::CommandRejected { reason, .. } => Some(reason.clone()),
            _ => None,
        });
        Ok(NativeStep {
            transaction,
            rejection,
            outcome: self.outcome(),
        })
    }

    pub fn command_for_bot(
        &self,
        bot: &mut dyn BotPolicy,
        token: DecisionToken,
    ) -> Option<PlayerCommand> {
        if bot.player_id() != token.player_id {
            return None;
        }
        let request = self
            .engine
            .pending_decisions()
            .find(|decision| DecisionToken::from(*decision) == token)?;
        bot.command_for(
            &DecisionRequest::from_open_decision(request),
            self.decision_context(token)?,
        )
    }

    pub(crate) fn engine(&self) -> &GameEngine {
        &self.engine
    }

    /// Dispatches only the current actor's view to trusted Rust consumers.
    pub(crate) fn decision_context(
        &self,
        token: DecisionToken,
    ) -> Option<PlayerDecisionContext<'_>> {
        if self.failure.is_some() || !self.is_current(token) {
            return None;
        }
        let engine = self.engine();
        let player = token.player_id;
        let factory = ContextFactory {
            state: engine.table(),
            index: engine.index(),
            visibility: &VISIBILITY,
            domestic_trade_enabled: engine.domestic_trade_enabled(),
            trade_sessions: engine.trade_sessions(),
        };
        let search = SearchFactory::new(engine.table(), VISIBILITY.player_policy(player), player);
        Some(factory.player_decision_context(player, Some(search)))
    }

    fn is_current(&self, token: DecisionToken) -> bool {
        self.engine
            .pending_decisions()
            .any(|decision| DecisionToken::from(decision) == token)
    }

    fn fail(
        &mut self,
        error: SessionError,
        response: DecisionResponse,
        transaction: Option<EventTransaction>,
    ) -> Result<NativeStep, SessionError> {
        self.failure = Some(Box::new(NativeFailure {
            error: error.clone(),
            response,
            transaction,
        }));
        Err(error)
    }
}

fn check_topology(players: usize, hexes: usize) -> Result<(), SessionError> {
    if players != SEAT_COUNT || hexes != HEX_COUNT {
        return Err(SessionError::UnsupportedBoard { players, hexes });
    }
    Ok(())
}

fn check_can_continue(engine: &GameEngine) -> Result<(), SessionError> {
    match engine.result() {
        Some(GameResult::Interrupted { reason }) => Err(SessionError::Interrupted {
            reason: reason.clone(),
        }),
        None if engine.pending_decisions().next().is_none() => Err(SessionError::NoDecision),
        _ => Ok(()),
    }
}

// SplitMix64's mixer, with disjoint inputs for the board, deck, engine, and each seat.
fn stream_seed(seed: u64, stream: u64) -> u64 {
    let input = seed.wrapping_add(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(stream + 1));
    let first = (input ^ (input >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let second = (first ^ (first >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    second ^ (second >> 31)
}

#[cfg(test)]
mod tests;
