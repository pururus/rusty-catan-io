use std::collections::{BTreeSet, VecDeque};

use catan_bots::{greedy::GreedyAgent, lazy::LazyAgent, random::RandomAgent};
use catan_core::{
    dice_roll,
    gameplay::{
        field::layout::standard_arrangement,
        game::{
            command::{InitCommand, RegularCommand},
            decision::{DecisionId, DecisionKind, DecisionLifetime, OpenDecision},
            input::{TradeCommand, TradeResponseCommand},
        },
        primitives::{
            build::{Build, Road},
            resource::Resource,
            trade::PlayerTrade,
        },
        random::{DiceProvider, GameRandomBuilder},
    },
    math::dice::DiceRoll,
};
use rand::Rng;
use serde_json::{Value, json};

use super::*;

const P0: PlayerId = PlayerId::new(0);
const P1: PlayerId = PlayerId::new(1);

fn native_bot_step(
    session: &mut GameSession,
    bots: &mut [impl BotPolicy; SEAT_COUNT],
) -> NativeStep {
    bot_step_for(session, bots, session.native_requests()[0].token()).1
}

fn bot_step_for(
    session: &mut GameSession,
    bots: &mut [impl BotPolicy; SEAT_COUNT],
    token: DecisionToken,
) -> (DecisionResponse, NativeStep) {
    let command = session
        .command_for_bot(&mut bots[token.player_id.index()], token)
        .unwrap();
    let response = DecisionResponse { token, command };
    let step = session.submit_native(response.clone()).unwrap();
    assert!(step.rejection.is_none(), "{:?}", step.rejection);
    (response, step)
}

fn random_trace(domestic_trade_enabled: bool) -> (EpisodeOutcome, Vec<Value>) {
    let mut session = GameSession::new(SessionConfig {
        seed: 2026,
        max_turns: Some(30),
        domestic_trade_enabled,
        ..SessionConfig::default()
    })
    .unwrap();
    let seeds: [u64; SEAT_COUNT] = std::array::from_fn(|id| {
        session
            .opponent_seed(PlayerId::try_from(id).unwrap())
            .unwrap()
    });
    assert_eq!(seeds.into_iter().collect::<BTreeSet<_>>().len(), SEAT_COUNT);
    let mut bots = std::array::from_fn(|id| {
        RandomAgent::with_seed(PlayerId::try_from(id).unwrap(), seeds[id])
    });
    let mut trace = vec![json!({
        "snapshot": session.engine().snapshot(),
        "start": session.start_transaction(),
    })];
    let mut last_request = None;
    for _ in 0..2000 {
        let requests = session.native_requests();
        // Trade responses remain open; each pending actor needs a turn to reply.
        let request = requests
            .iter()
            .find(|request| last_request.is_none_or(|last| request.id() > last))
            .unwrap_or(&requests[0]);
        last_request = Some(request.id());
        let (response, step) = bot_step_for(&mut session, &mut bots, request.token());
        trace.push(json!([requests, response, step.transaction]));
        if let Some(outcome) = step.outcome {
            assert!(session.native_requests().is_empty());
            assert_eq!(session.outcome(), Some(outcome));
            assert!(session.failure().is_none());
            return (outcome, trace);
        }
    }
    panic!("the shortened match never reached a native result");
}

#[test]
fn repeats_the_full_request_and_event_trace_in_both_profiles() {
    for enabled in [false, true] {
        let first = random_trace(enabled);
        let second = random_trace(enabled);
        assert_eq!(first, second);
        assert_eq!(first.0, EpisodeOutcome::LimitReached { turns: 30 });
    }
}

#[test]
fn greedy_players_complete_a_match_with_a_native_winner() {
    let mut session = GameSession::new(SessionConfig {
        seed: 2026,
        domestic_trade_enabled: false,
        ..SessionConfig::default()
    })
    .unwrap();
    let mut bots = std::array::from_fn(|id| GreedyAgent::new(PlayerId::try_from(id).unwrap()));
    for _ in 0..3000 {
        if let Some(result) = native_bot_step(&mut session, &mut bots).outcome {
            assert!(matches!(result, EpisodeOutcome::Win(_)), "{result:?}");
            return;
        }
    }
    panic!("the full match never reached a native result");
}

#[test]
fn preflight_rejects_stale_and_wrong_player_tokens_without_submitting() {
    let mut session = GameSession::new(SessionConfig::default()).unwrap();
    let mut bot = LazyAgent::new(P0);
    let request = &session.native_requests()[0];
    let response = DecisionResponse {
        token: request.token(),
        command: session.command_for_bot(&mut bot, request.token()).unwrap(),
    };
    let before = json!(session.engine().snapshot());
    let mismatched = DecisionResponse {
        token: DecisionToken {
            player_id: P1,
            ..response.token
        },
        command: response.command.clone(),
    };
    let wrong_token = mismatched.token;
    assert!(matches!(
        session.submit_native(mismatched),
        Err(SessionError::StaleDecision(token)) if token == wrong_token
    ));
    assert_eq!(json!(session.engine().snapshot()), before);

    session.submit_native(response.clone()).unwrap();
    let after_settlement = json!(session.engine().snapshot());
    let current = &session.native_requests()[0];
    assert!(matches!(current.kind(), DecisionKind::InitialRoad { .. }));
    assert_ne!(current.token(), response.token);
    assert!(matches!(
        session.submit_native(response.clone()),
        Err(SessionError::StaleDecision(token)) if token == response.token
    ));
    assert_eq!(json!(session.engine().snapshot()), after_settlement);

    let wrong_phase = session
        .submit_native(DecisionResponse {
            token: current.token(),
            command: PlayerCommand::InitCommand(InitCommand::RollDice),
        })
        .unwrap();
    assert_eq!(
        wrong_phase.rejection,
        Some(CommandRejectionReason::WrongPhase)
    );
    assert_eq!(json!(session.engine().snapshot()), after_settlement);
    assert_eq!(session.native_requests()[0].token(), current.token());
}

#[derive(Debug)]
struct DiceScript(VecDeque<DiceRoll>);

impl DiceProvider for DiceScript {
    fn roll(&mut self, _rng: &mut dyn Rng) -> DiceRoll {
        self.0.pop_front().expect("unplanned dice roll")
    }
}

#[test]
fn accepts_a_fixed_board_and_a_scripted_rust_dice_provider() {
    let arrangement = standard_arrangement();
    let expected_arrangement = json!(&arrangement);
    let mut session = GameSession::with_random(
        SessionConfig {
            arrangement: Some(arrangement),
            max_turns: Some(2),
            ..SessionConfig::default()
        },
        GameRandom::seeded(10),
        GameRandomBuilder::from_rng(SmallRng::seed_from_u64(11))
            .dice(DiceScript(VecDeque::from([dice_roll!(6), dice_roll!(7)])))
            .build(),
    )
    .unwrap();
    assert_eq!(json!(session.config().arrangement), expected_arrangement);
    let mut bots = std::array::from_fn(|id| LazyAgent::new(PlayerId::try_from(id).unwrap()));
    let mut rolls = Vec::new();
    while session.outcome().is_none() {
        let step = native_bot_step(&mut session, &mut bots);
        rolls.extend(
            step.transaction
                .events
                .iter()
                .filter_map(|event| match event {
                    GameEvent::DiceRolled { value, .. } => Some(*value),
                    _ => None,
                }),
        );
    }
    assert_eq!(rolls, [dice_roll!(6), dice_roll!(7)]);
    assert_eq!(
        session.outcome(),
        Some(EpisodeOutcome::LimitReached { turns: 2 })
    );
}

fn regular_fixture(domestic_trade_enabled: bool, max_invalid_actions: u64) -> GameSession {
    let mut game = SetupGameState::new_with_seed(FieldBuildParam::default(), 0).finish();
    game.transfer_from_bank(Resource::Brick.into(), P0).unwrap();
    game.transfer_from_bank(Resource::Wood.into(), P1).unwrap();
    let mut engine = GameEngine::new_with_options(
        game,
        RunOptions {
            domestic_trade_enabled: Some(domestic_trade_enabled),
            max_invalid_actions: Some(max_invalid_actions),
            random: GameRandom::seeded(0),
            ..RunOptions::default()
        },
    );
    engine
        .apply_event(&GameEvent::DecisionOpened(OpenDecision {
            id: DecisionId(0),
            player_id: P0,
            kind: DecisionKind::RegularCommand,
            lifetime: DecisionLifetime::OneShot,
        }))
        .unwrap();
    GameSession::from_engine(
        SessionConfig {
            domestic_trade_enabled,
            max_invalid_actions: Some(max_invalid_actions),
            ..SessionConfig::default()
        },
        engine,
    )
    .unwrap()
}

#[test]
fn native_trade_exposes_all_requests_and_keeps_reusable_tokens_open() {
    let offer = PlayerTrade {
        give: Resource::Brick.into(),
        take: Resource::Wood.into(),
    };
    for enabled in [false, true] {
        let mut session = regular_fixture(enabled, 10);
        let native_token = session.native_requests()[0].token();
        let proposal = session
            .submit_native(DecisionResponse {
                token: native_token,
                command: PlayerCommand::Trade(TradeCommand::Propose { offer }),
            })
            .unwrap();
        if !enabled {
            assert!(proposal.rejection.is_some());
            assert!(session.engine().trade_sessions().is_empty());
            assert_eq!(session.native_requests()[0].token(), native_token);
            continue;
        }
        assert!(proposal.rejection.is_none());
        let requests = session.native_requests();
        assert_eq!(requests.len(), 4);
        let peer = requests
            .iter()
            .find(|request| request.player_id() == P1)
            .unwrap();
        let owner = requests
            .iter()
            .find(|request| request.player_id() == P0)
            .unwrap();
        assert!(matches!(peer.kind(), DecisionKind::TradeResponse { .. }));
        assert!(matches!(
            owner.kind(),
            DecisionKind::TradeOwnerAction { .. }
        ));
        let offer_id = session.engine().trade_sessions()[0].offers[0].id;
        for answer in [
            TradeResponseCommand::Reject,
            TradeResponseCommand::Accept { offer_id },
        ] {
            let result = session
                .submit_native(peer.respond_trade(TradeCommand::Respond(answer)).unwrap())
                .unwrap();
            assert!(result.rejection.is_none());
            assert!(
                session
                    .native_requests()
                    .iter()
                    .any(|request| request.token() == peer.token())
            );
        }
        let commit = session
            .submit_native(
                owner
                    .respond_trade(TradeCommand::Commit { offer_id })
                    .unwrap(),
            )
            .unwrap();
        assert!(commit.rejection.is_none());
        assert!(
            commit
                .transaction
                .events
                .iter()
                .any(|event| matches!(event, GameEvent::TradeCompleted { .. }))
        );
        assert!(matches!(
            session.native_requests()[0].kind(),
            DecisionKind::RegularCommand
        ));
    }
}

#[test]
fn rejects_a_fixture_without_a_native_request_or_terminal_result() {
    let game = SetupGameState::new_with_seed(FieldBuildParam::default(), 0).finish();
    assert!(matches!(
        GameSession::from_engine(SessionConfig::default(), GameEngine::new(game)),
        Err(SessionError::NoDecision)
    ));
}

#[test]
fn reports_interruption_and_preserves_a_native_failure_trace() {
    let mut session = regular_fixture(false, 1);
    let request = &session.native_requests()[0];
    let path = session.engine().table().board.paths()[0];
    let rejected_build = request
        .respond_regular(RegularCommand::Build(Build::Road(Road { path })))
        .unwrap();
    let error = session.submit_native(rejected_build.clone()).unwrap_err();
    assert!(matches!(error, SessionError::Interrupted { .. }));
    assert_eq!(session.outcome(), None);
    assert!(session.native_requests().is_empty());
    let failure = session.failure().unwrap();
    assert_eq!(failure.response.token, rejected_build.token);
    assert!(
        failure
            .transaction
            .as_ref()
            .unwrap()
            .events
            .iter()
            .any(|event| matches!(
                event,
                GameEvent::CommandRejected {
                    counts_toward_limit: true,
                    ..
                }
            ))
    );
    assert_eq!(session.submit_native(rejected_build).unwrap_err(), error);
}
