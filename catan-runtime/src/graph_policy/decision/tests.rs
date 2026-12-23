use catan_core::{
    dice_roll,
    gameplay::{
        field::state::{BuildCollection, FieldBuildParam},
        game::{
            command::{ChooseRobbedPlayerCommand, InitCommand, MoveRobberCommand},
            decision::{DecisionId, DecisionKind, DecisionLifetime, OpenDecision},
            engine::GameEngine,
            event::{EventTransaction, EventVisibility, GameEvent},
            index::GameIndex,
            input::{DecisionRequest, DecisionResponse, PlayerCommand},
            legal,
            output::GameOutput,
            run::RunOptions,
            state::{GameState, SetupGameState},
        },
        primitives::{
            build::{BoardBuildData, Build, Establishment, EstablishmentType, Road},
            dev_card::{DevCardKind, UsableDevCard},
            player::PlayerId,
            resource::{Resource, ResourceSet},
            trade::{BankTrade, BankTradeKind},
            turn::GameTurn,
        },
        random::{FixedDice, GameRandom, GameRandomBuilder, ResourcePicker},
    },
    topology::{Hex, Intersection, Path},
};
use rand::{Rng, SeedableRng, rngs::SmallRng, seq::IteratorRandom};
use serde_json::json;

use super::*;
use crate::{
    catanatron::Topology,
    graph_policy::session::{EpisodeOutcome, GameSession, SessionConfig},
    sync_host::SeatFrame,
};

const P0: PlayerId = PlayerId::new(0);
const P1: PlayerId = PlayerId::new(1);
const P2: PlayerId = PlayerId::new(2);
const P3: PlayerId = PlayerId::new(3);

fn action_id(action: Action) -> u32 {
    action.encode().unwrap()
}

fn play(session: &mut GraphSession, action: Action) -> GraphStep {
    let key = session.frame().unwrap().key;
    session.step(key, action_id(action)).unwrap()
}

fn game() -> GameState {
    SetupGameState::new_with_seed(FieldBuildParam::default(), 0).finish()
}

fn from_game(
    game: GameState,
    actor: PlayerId,
    kind: DecisionKind,
    random: GameRandom,
) -> GameSession {
    let mut engine = GameEngine::new_with_options(
        game,
        RunOptions {
            domestic_trade_enabled: Some(false),
            random,
            ..RunOptions::default()
        },
    );
    engine
        .apply_event(&GameEvent::DecisionOpened(OpenDecision {
            id: DecisionId(0),
            player_id: actor,
            kind,
            lifetime: DecisionLifetime::OneShot,
        }))
        .unwrap();
    GameSession::from_engine(
        SessionConfig {
            domestic_trade_enabled: false,
            episode_id: 17,
            ..SessionConfig::default()
        },
        engine,
    )
    .unwrap()
}

fn robber_game(hands: &[ResourceSet]) -> (GameState, Hex) {
    let mut game = game();
    let target = game
        .board
        .arrangement
        .hex_iter()
        .find(|tile| *tile != game.board_state.robber_pos)
        .unwrap();
    let vertices = target.vertices_arr();
    let mut builds = vec![BuildCollection::default(); 4];
    for (index, resources) in hands.iter().enumerate() {
        let player = PlayerId::try_from(index + 1).unwrap();
        builds[player.index()].establishments.push(Establishment {
            vtx: vertices[2 * index],
            stage: EstablishmentType::Settlement,
        });
        game.transfer_from_bank(*resources, player).unwrap();
    }
    game.builds = BoardBuildData::from_build_collections(builds);
    (game, target)
}

pub(crate) fn robber_fixture(victims: usize) -> (GameSession, Hex) {
    let hands = [ResourceSet {
        wood: 1,
        brick: 1,
        ..ResourceSet::EMPTY
    }; 3];
    robber_fixture_with_hands(&hands[..victims])
}

pub(crate) fn robber_fixture_with_hands(hands: &[ResourceSet]) -> (GameSession, Hex) {
    let (game, target) = robber_game(hands);
    let random = GameRandomBuilder::from_rng(SmallRng::seed_from_u64(0))
        .dice(FixedDice::new(dice_roll!(7)))
        .build();
    let mut session = from_game(game, P0, DecisionKind::InitCommand, random);
    let request = &session.native_requests()[0];
    let roll = session
        .submit_native(request.respond_init(InitCommand::RollDice).unwrap())
        .unwrap();
    assert!(roll.rejection.is_none());
    assert_eq!(
        session.native_requests()[0].kind(),
        DecisionKind::MoveRobber
    );
    (session, target)
}

#[test]
fn action_codec_is_a_bijection_with_the_pinned_ranges() {
    assert_eq!(ACTION_COUNT, 5648);
    assert_eq!(
        ACTION_HEADS.map(|head| (head.start, head.end())),
        [
            (0, 3),
            (3, 8),
            (8, 62),
            (62, 134),
            (134, 188),
            (188, 283),
            (283, 378),
            (378, 438),
            (438, 443),
            (443, 458),
            (458, 463),
            (463, 464),
            (464, 536),
            (536, 5648)
        ]
    );
    for index in 0..ACTION_COUNT {
        assert_eq!(action_id(Action::decode(index).unwrap()), index);
    }
    for action in [
        Action::Robber {
            hex: 0,
            victim: Some(PlayerId::new(4)),
        },
        Action::Knight {
            hex: 19,
            victim: None,
        },
        Action::RoadBuildPair(20, 20),
        Action::RoadBuildPair(72, 0),
        Action::BankTrade(BankTrade {
            kind: BankTradeKind::BankGeneric,
            give: Resource::Wood,
            take: Resource::Wood,
        }),
        Action::YearOfPlenty(Resource::Ore, Resource::Wood),
        Action::Settlement(54),
    ] {
        assert_eq!(
            action.encode(),
            Err(ActionCodecError::InvalidAction(action))
        );
    }
    assert_eq!(
        Action::decode(ACTION_COUNT),
        Err(ActionCodecError::OutOfRange(ACTION_COUNT))
    );
    assert_eq!(
        action_id(Action::Robber {
            hex: 0,
            victim: None
        }),
        192
    );
    assert_eq!(
        action_id(Action::Knight {
            hex: 18,
            victim: Some(P3)
        }),
        376
    );
    assert_eq!(action_id(Action::RoadBuildPair(71, 70)), ACTION_COUNT - 1);
}

#[test]
fn initial_settlement_rewards_the_builder_and_charges_each_opponent() {
    let mut session = GraphSession::new(SessionConfig {
        domestic_trade_enabled: false,
        ..SessionConfig::default()
    })
    .unwrap();
    let frame = session.frame().unwrap();
    assert_eq!(frame.key.actor, P0);
    let id = frame.mask.iter().position(|allowed| *allowed).unwrap() as u32;
    let step = session.step(frame.key, id).unwrap();
    assert!(step.outcome.is_none());
    let loss = -0.05 / 3.0;
    for (actual, expected) in step.rewards.into_iter().zip([0.05, loss, loss, loss]) {
        assert!((actual - expected).abs() < 1e-6);
    }
}

#[test]
fn hidden_victory_point_shapes_reward_without_revealing_the_draw_event() {
    let mut state = game();
    state
        .transfer_from_bank(catan_core::constants::costs::DEV_CARD, P0)
        .unwrap();
    state.bank.dev_cards = vec![DevCardKind::VictoryPoint];
    let mut session = GraphSession::from_native(from_game(
        state,
        P0,
        DecisionKind::RegularCommand,
        GameRandom::seeded(0),
    ))
    .unwrap();
    let key = session.frame().unwrap().key;
    let step = session
        .step_for_observer(key, action_id(Action::BuyDevCard), P1)
        .unwrap();
    assert!(step.outcome.is_none());
    assert!(
        !step
            .events
            .iter()
            .any(|event| matches!(event, GameEvent::DevCardDrawn { .. }))
    );
    let loss = -0.05 / 3.0;
    for (actual, expected) in step.rewards.into_iter().zip([0.05, loss, loss, loss]) {
        assert!((actual - expected).abs() < 1e-6);
    }
}

#[test]
fn fresh_masked_session_completes_setup_and_reaches_the_configured_limit() {
    let mut session = GraphSession::new(SessionConfig {
        seed: 56,
        max_turns: Some(12),
        domestic_trade_enabled: false,
        ..SessionConfig::default()
    })
    .unwrap();
    assert!(matches!(
        GraphSession::new(SessionConfig::default()),
        Err(GraphError::DomesticTradeEnabled)
    ));
    let mut random = SmallRng::seed_from_u64(101);
    let mut setup = Vec::new();
    for sequence in 0..500 {
        let frame = session.frame().unwrap();
        assert_eq!(frame.key.decision_seq, sequence);
        if frame.kind == DecisionKind::InitialSettlement {
            setup.push(frame.key.actor.get());
        }
        let id = (0..ACTION_COUNT)
            .filter(|id| frame.mask[*id as usize])
            .choose(&mut random)
            .unwrap();
        let step = session.step(frame.key, id).unwrap();
        if let Some(outcome) = step.outcome {
            assert_eq!(outcome, EpisodeOutcome::LimitReached { turns: 12 });
            assert_eq!(step.rewards, [0.0; 4]);
            assert!(step.next_frame.is_none());
            assert_eq!(setup, [0, 1, 2, 3, 3, 2, 1, 0]);
            return;
        }
    }
    panic!("masked match did not end at its configured limit");
}

fn project_public(events: impl IntoIterator<Item = GameEvent>) -> Vec<GameEvent> {
    events
        .into_iter()
        .filter(|event| EventVisibility::for_event(event) == EventVisibility::Public)
        .collect()
}

fn respond_as_host_seat(
    session: &GameSession,
    adapter: &mut HostDecision,
    request: &DecisionRequest,
    choose: impl FnMut(&GraphFrame) -> Result<u32, String>,
) -> Result<DecisionResponse, String> {
    let output = GameOutput::DecisionOpened(request.clone());
    let game = session.engine().lifecycle().game().unwrap();
    adapter.respond(
        &SeatFrame {
            player_id: request.player_id(),
            output: &output,
            view: session.decision_context(request.token()).unwrap(),
            dev_card_used_this_turn: session.engine().dev_card_used_this_turn(),
            turn_owner: game.turn.get_turn_index(),
            turn_number: game.turn.get_turns_played(),
        },
        request,
        choose,
    )
}

#[test]
fn host_seat_drafts_one_native_discard_with_the_acting_players_view() {
    let mut state = game();
    let hand = ResourceSet {
        brick: 1,
        ore: 7,
        ..ResourceSet::EMPTY
    };
    state.transfer_from_bank(hand, P2).unwrap();
    state
        .transfer_from_bank(Resource::Sheep.into(), P1)
        .unwrap();
    let random = GameRandomBuilder::from_rng(SmallRng::seed_from_u64(0))
        .dice(FixedDice::new(dice_roll!(7)))
        .build();
    let mut session = from_game(state, P0, DecisionKind::InitCommand, random);
    let roll = session.native_requests()[0]
        .respond_init(InitCommand::RollDice)
        .unwrap();
    session.submit_native(roll).unwrap();
    let request = &session.native_requests()[0];
    assert_eq!(request.player_id(), P2);
    let mut adapter = HostDecision::default();
    let mut samples = 0;
    let brick = action_id(Action::Discard(Resource::Brick));
    let ore = action_id(Action::Discard(Resource::Ore));
    let response = respond_as_host_seat(&session, &mut adapter, request, |frame| {
        assert_eq!(frame.key.actor, P2);
        assert_eq!(frame.key.decision_seq, samples);
        assert_eq!(frame.discard.unwrap().remaining(), 4 - samples as u16);
        assert_eq!(frame.observation.global[12], 1.0); // P0 still owns the turn.
        assert_eq!(
            &frame.observation.global[18..23],
            &[0.0, 1.0, 0.0, 0.0, 7.0]
        );
        assert_eq!(frame.mask[brick as usize], samples == 0);
        samples += 1;
        Ok(if samples == 1 { brick } else { ore })
    })
    .unwrap();
    assert_eq!(samples, 4);
    assert_eq!(response.token, request.token());
    assert!(
        matches!(response.command, PlayerCommand::DiscardHalf(discard)
        if discard.0.brick == 1 && discard.0.ore == 3)
    );
    assert!(session.submit_native(response).unwrap().rejection.is_none());
}

#[test]
fn host_seat_rejects_masked_actions_and_reuses_the_selected_robber_victim() {
    let (mut session, target) = robber_fixture(2);
    let move_request = &session.native_requests()[0];
    let mut adapter = HostDecision::default();
    let bad = respond_as_host_seat(&session, &mut adapter, move_request, |_| Ok(ACTION_COUNT));
    assert!(bad.unwrap_err().contains("illegal action"));

    let hex = Topology::base().tile_id(target).unwrap() as u8;
    let action = action_id(Action::Robber {
        hex,
        victim: Some(P2),
    });
    let response = respond_as_host_seat(&session, &mut adapter, move_request, |frame| {
        assert!(frame.mask[action as usize]);
        Ok(action)
    })
    .unwrap();
    assert!(session.submit_native(response).unwrap().rejection.is_none());
    let victim_request = &session.native_requests()[0];
    assert_ne!(victim_request.token(), move_request.token());
    let response = respond_as_host_seat(&session, &mut adapter, victim_request, |_| {
        panic!("live victim request must reuse the previous inference")
    })
    .unwrap();
    assert_eq!(response.token, victim_request.token());
    assert!(matches!(
        response.command,
        PlayerCommand::ChooseRobbedPlayer(ChooseRobbedPlayerCommand(P2))
    ));

    let mut restored_adapter = HostDecision::default();
    respond_as_host_seat(&session, &mut restored_adapter, victim_request, |frame| {
        let legal: Vec<_> = (0..ACTION_COUNT)
            .filter(|id| frame.mask[*id as usize])
            .collect();
        assert_eq!(
            legal,
            [
                action_id(Action::Robber {
                    hex,
                    victim: Some(P1)
                }),
                action
            ]
        );
        Ok(action)
    })
    .unwrap();

    let robbery = session.submit_native(response).unwrap();
    assert!(robbery.rejection.is_none());
    assert!(
        robbery
            .transaction
            .events
            .iter()
            .any(|event| matches!(event, GameEvent::ResourceStolen { robbed_id: P2, .. }))
    );
}

fn native_robbery(
    session: &mut GameSession,
    hex: Hex,
    victim: Option<PlayerId>,
    multiple: bool,
) -> Vec<EventTransaction> {
    let movement = &session.native_requests()[0];
    let response = movement
        .respond_move_robber(MoveRobberCommand(hex))
        .unwrap();
    let mut records = vec![session.submit_native(response).unwrap().transaction];
    if multiple {
        let request = &session.native_requests()[0];
        assert_eq!(
            request.kind(),
            DecisionKind::ChooseRobbedPlayer { robber_pos: hex }
        );
        assert_eq!(request.player_id(), movement.player_id());
        assert_ne!(request.token(), movement.token());
        let response = request
            .respond_choose_robbed_player(ChooseRobbedPlayerCommand(victim.unwrap()))
            .unwrap();
        records.push(session.submit_native(response).unwrap().transaction);
    }
    records
}

#[test]
fn robber_pairs_match_direct_native_steps_for_every_victim() {
    for victims in 0..=3 {
        let targets = if victims == 0 {
            vec![None]
        } else {
            (1..=victims)
                .map(|id| Some(PlayerId::try_from(id).unwrap()))
                .collect()
        };
        for victim in targets {
            let (native, hex) = robber_fixture(victims);
            let mut session = GraphSession::from_native(native).unwrap();
            let hex_id = session.topology().tile_id(hex).unwrap() as u8;
            let key = session.frame().unwrap().key;
            assert_eq!(key.decision_seq, 0);
            let before = json!(session.engine().snapshot());
            let invalid_victim = if victims == 0 { Some(P1) } else { None };
            let invalid_id = action_id(Action::Robber {
                hex: hex_id,
                victim: invalid_victim,
            });
            let invalid_target = action_id(Action::Robber {
                hex: hex_id,
                victim: Some(P0),
            });
            assert_eq!(
                session.step(key, invalid_id).unwrap_err(),
                GraphError::MaskedAction(invalid_id)
            );
            assert_eq!(
                session.step(key, invalid_target).unwrap_err(),
                GraphError::MaskedAction(invalid_target)
            );
            assert_eq!(json!(session.engine().snapshot()), before);
            assert!(session.failure().is_none());
            let (mut reference, _) = robber_fixture(victims);
            let direct = native_robbery(&mut reference, hex, victim, victims > 1);
            let step = play(
                &mut session,
                Action::Robber {
                    hex: hex_id,
                    victim,
                },
            );
            let next = step.next_frame.as_ref().unwrap();
            assert_eq!(next.kind, DecisionKind::RegularCommand);
            assert_eq!(next.key.decision_seq, 1);
            assert_eq!(step.native_commands, direct.len());
            assert_eq!(step.outcome, reference.outcome());
            let direct_events: Vec<_> = direct
                .into_iter()
                .flat_map(|transaction| transaction.events)
                .collect();
            assert_eq!(
                json!(project_public(step.events.clone())),
                json!(project_public(direct_events.clone()))
            );
            assert_eq!(json!(step.events), json!(direct_events));
            assert_eq!(
                json!(session.engine().snapshot()),
                json!(reference.engine().snapshot())
            );

            let after = json!(session.engine().snapshot());
            assert!(matches!(
                session.step(key, 0),
                Err(GraphError::StaleFrame { .. })
            ));
            assert_eq!(json!(session.engine().snapshot()), after);
        }
    }
}

#[derive(Debug)]
struct NoTheft;

impl ResourcePicker for NoTheft {
    fn pick(&mut self, _resources: &ResourceSet, _rng: &mut dyn Rng) -> Option<Resource> {
        None
    }
}

#[test]
fn partial_robber_failure_preserves_both_commands_and_fresh_token() {
    let (state, hex) = robber_game(&[Resource::Wood.into(), Resource::Brick.into()]);
    let random = GameRandomBuilder::from_rng(SmallRng::seed_from_u64(0))
        .resource_picker(NoTheft)
        .build();
    let mut session =
        GraphSession::from_native(from_game(state, P0, DecisionKind::MoveRobber, random)).unwrap();
    let key = session.frame().unwrap().key;
    let action = action_id(Action::Robber {
        hex: session.topology().tile_id(hex).unwrap() as u8,
        victim: Some(P1),
    });
    let error = session.step(key, action).unwrap_err();
    let trace = session.failure().unwrap();
    assert_eq!(trace.key, key);
    assert_eq!(trace.action_id, action);
    assert_eq!(trace.commands.len(), 2);
    assert_eq!(trace.transactions.len(), 2);
    assert_ne!(trace.commands[0].token, trace.commands[1].token);
    assert!(matches!(
        trace.commands[1].command,
        PlayerCommand::ChooseRobbedPlayer(ChooseRobbedPlayerCommand(P1))
    ));
    assert!(session.frame().is_none());
    assert_eq!(session.step(key, action).unwrap_err(), error);
}

#[test]
fn discard_drafts_roll_over_to_fresh_keys_and_commit_one_packet_per_actor() {
    let mut state = game();
    state.turn = GameTurn::new_with_initial_index(4, 2).unwrap();
    for (actor, resources) in [
        (
            P0,
            ResourceSet {
                sheep: 7,
                ..ResourceSet::EMPTY
            },
        ),
        (
            P1,
            ResourceSet {
                wood: 9,
                ..ResourceSet::EMPTY
            },
        ),
        (
            P2,
            ResourceSet {
                brick: 1,
                ore: 7,
                ..ResourceSet::EMPTY
            },
        ),
        (
            P3,
            ResourceSet {
                wheat: 11,
                ..ResourceSet::EMPTY
            },
        ),
    ] {
        state.transfer_from_bank(resources, actor).unwrap();
    }
    let random = GameRandomBuilder::from_rng(SmallRng::seed_from_u64(0))
        .dice(FixedDice::new(dice_roll!(7)))
        .build();
    let mut session =
        GraphSession::from_native(from_game(state, P2, DecisionKind::InitCommand, random)).unwrap();
    let roll = play(&mut session, Action::RollDice);
    assert_eq!(roll.native_commands, 1);
    let first = roll.next_frame.unwrap();
    assert_eq!(first.key.actor, P2);
    assert_eq!(first.kind, DecisionKind::DiscardHalf { required: 4 });

    let before = json!(session.engine().snapshot());
    let drafted = play(&mut session, Action::Discard(Resource::Brick));
    assert_eq!(drafted.native_commands, 0);
    assert!(drafted.events.is_empty());
    let second = drafted.next_frame.unwrap();
    assert_eq!(second.key.decision_seq, first.key.decision_seq + 1);
    assert_eq!(second.discard.unwrap().selected[Resource::Brick], 1);
    assert_eq!(second.discard.unwrap().remaining(), 3);
    assert!(!second.mask[action_id(Action::Discard(Resource::Brick)) as usize]);
    assert_eq!(json!(session.engine().snapshot()), before);
    assert!(matches!(
        session.step(first.key, action_id(Action::Discard(Resource::Ore))),
        Err(GraphError::StaleFrame { .. })
    ));
    assert_eq!(json!(session.engine().snapshot()), before);
    for (actor, resource, amount) in [
        (P2, Resource::Ore, 3),
        (P3, Resource::Wheat, 5),
        (P1, Resource::Wood, 4),
    ] {
        assert_eq!(session.frame().unwrap().key.actor, actor);
        for choice in 1..=amount {
            let step = play(&mut session, Action::Discard(resource));
            let final_choice = choice == amount;
            assert_eq!(step.native_commands, usize::from(final_choice));
            assert_eq!(
                step.events.iter().filter(|event| matches!(event, GameEvent::PlayerDiscarded { player_id, .. } if *player_id == actor)).count(),
                usize::from(final_choice)
            );
            if final_choice {
                assert!(
                    step.next_frame
                        .unwrap()
                        .discard
                        .is_none_or(|draft| draft.selected.is_empty())
                );
            }
        }
    }
    assert_eq!(session.frame().unwrap().kind, DecisionKind::MoveRobber);
    assert_eq!(session.frame().unwrap().key.actor, P2);
}

fn grant_card(game: &mut GameState, card: UsableDevCard) {
    let mut player = game.players.get_mut(P0);
    player.dev_cards_add(DevCardKind::Usable(card));
    player.dev_cards_reset_queue();
}

#[test]
fn development_card_masks_respect_phase_already_used_and_bank_shortage() {
    for kind in [
        DecisionKind::InitCommand,
        DecisionKind::PostDiceCommand,
        DecisionKind::RegularCommand,
        DecisionKind::PostDevCardCommand,
    ] {
        let mut state = game();
        state.bank.resources[Resource::Ore] = 1;
        state.bank.resources[Resource::Wheat] = 0;
        grant_card(&mut state, UsableDevCard::YearOfPlenty);
        grant_card(&mut state, UsableDevCard::Monopoly);
        let mut session =
            GraphSession::from_native(from_game(state, P0, kind, GameRandom::seeded(0))).unwrap();
        let frame = session.frame().unwrap();
        let allow = |action| frame.mask[action_id(action) as usize];
        assert!(!allow(Action::YearOfPlenty(Resource::Ore, Resource::Ore)));
        assert!(!allow(Action::YearOfPlentyOne(Resource::Wheat)));
        assert_eq!(
            allow(Action::YearOfPlenty(Resource::Wood, Resource::Ore)),
            kind != DecisionKind::PostDevCardCommand
        );
        assert_eq!(
            allow(Action::Monopoly(Resource::Ore)),
            kind != DecisionKind::PostDevCardCommand
        );
        assert_eq!(
            allow(Action::YearOfPlentyOne(Resource::Ore)),
            kind != DecisionKind::PostDevCardCommand
        );
        if kind == DecisionKind::PostDevCardCommand {
            assert_eq!(frame.mask.iter().filter(|allowed| **allowed).count(), 1);
            assert!(allow(Action::RollDice));
            continue;
        }
        let step = play(&mut session, Action::YearOfPlentyOne(Resource::Ore));
        let next = step.next_frame.unwrap();
        assert_eq!(
            next.kind,
            if kind == DecisionKind::InitCommand {
                DecisionKind::PostDevCardCommand
            } else {
                DecisionKind::RegularCommand
            }
        );
        assert!(!next.mask[action_id(Action::Monopoly(Resource::Ore)) as usize]);
        assert_eq!(
            session.engine().table().players.get(P0).resources()[Resource::Ore],
            1
        );
    }
}

fn give_three_settlements(state: &mut GameState) -> [Intersection; 3] {
    let mut settlements = Vec::new();
    let board = state.board.clone();
    for &vertex in board.intersections() {
        if state.builds.try_init_settlement(P0, vertex).is_ok() {
            settlements.push(vertex);
            if settlements.len() == 3 {
                break;
            }
        }
    }
    settlements.try_into().unwrap()
}

fn grant_hidden_points(state: &mut GameState) {
    for _ in 0..5 {
        state
            .players
            .get_mut(P0)
            .dev_cards_add(DevCardKind::VictoryPoint);
    }
}

#[test]
fn winning_knight_finishes_before_the_robber_moves() {
    let (mut state, target) = robber_game(&[Resource::Wood.into()]);
    give_three_settlements(&mut state);
    grant_hidden_points(&mut state);
    for _ in 0..2 {
        grant_card(&mut state, UsableDevCard::Knight);
        state
            .players
            .get_mut(P0)
            .dev_cards_move_to_used(UsableDevCard::Knight)
            .unwrap();
    }
    grant_card(&mut state, UsableDevCard::Knight);
    let robber_before = state.board_state.robber_pos;
    for kind in [
        DecisionKind::InitCommand,
        DecisionKind::PostDiceCommand,
        DecisionKind::RegularCommand,
    ] {
        let mut session =
            GraphSession::from_native(from_game(state.clone(), P0, kind, GameRandom::seeded(0)))
                .unwrap();
        let hex = session.topology().tile_id(target).unwrap() as u8;
        let step = play(
            &mut session,
            Action::Knight {
                hex,
                victim: Some(P1),
            },
        );
        assert_eq!(step.native_commands, 1);
        assert_eq!(step.outcome, Some(EpisodeOutcome::Win(P0)));
        let loss = -1.1 / 3.0;
        for (actual, expected) in step.rewards.into_iter().zip([1.1, loss, loss, loss]) {
            assert!((actual - expected).abs() < 1e-6);
        }
        assert!(step.next_frame.is_none());
        assert!(step.events.iter().any(|event| matches!(
            event,
            GameEvent::DevCardPlayed {
                card: UsableDevCard::Knight,
                ..
            }
        )));
        assert!(!step.events.iter().any(|event| matches!(
            event,
            GameEvent::RobberMoved { .. } | GameEvent::ResourceStolen { .. }
        )));
        assert_eq!(
            session.engine().table().board_state.robber_pos,
            robber_before
        );
        assert_eq!(
            *session.engine().table().players.get(P1).resources(),
            Resource::Wood.into()
        );
    }
}

fn winning_road_game() -> (GameState, Path) {
    let mut state = game();
    let settlements = give_three_settlements(&mut state);
    let first = settlements[0]
        .paths_arr()
        .into_iter()
        .find(|path| state.board.paths().contains(path))
        .unwrap();
    state
        .builds
        .try_init_road(P0, settlements[0], Road { path: first })
        .unwrap();
    let plan = legal::legal_k_road_extensions::<4>(&state.builds, P0, state.board.paths())
        .find(|plan| {
            let mut candidate = state.clone();
            for path in plan {
                candidate
                    .builds
                    .try_build(P0, Build::Road(Road { path: *path }))
                    .unwrap();
            }
            GameIndex::rebuild(&candidate).longest_road_lengths[0] == 5
        })
        .unwrap();
    for path in &plan[..3] {
        state
            .builds
            .try_build(P0, Build::Road(Road { path: *path }))
            .unwrap();
    }
    grant_hidden_points(&mut state);
    grant_card(&mut state, UsableDevCard::RoadBuild);
    (state, plan[3])
}

#[test]
fn winning_first_free_road_completes_both_the_single_and_pair_commands() {
    let (state, winning_road) = winning_road_game();
    let [_, second_road] =
        legal::legal_k_road_extensions::<2>(&state.builds, P0, state.board.paths())
            .find(|[first, _]| *first == winning_road)
            .unwrap();
    assert_eq!(
        legal::required_road_building_count(&state.builds, P0, state.board.paths()),
        2
    );
    for pair in [false, true] {
        let mut session = GraphSession::from_native(from_game(
            state.clone(),
            P0,
            DecisionKind::PostDiceCommand,
            GameRandom::seeded(0),
        ))
        .unwrap();
        let edge_id = |path| session.topology().edge_id(path).unwrap() as u8;
        let action = if pair {
            Action::RoadBuildPair(edge_id(winning_road), edge_id(second_road))
        } else {
            Action::RoadBuildOne(edge_id(winning_road))
        };
        let step = play(&mut session, action);
        assert_eq!(step.outcome, Some(EpisodeOutcome::Win(P0)));
        assert_eq!(step.native_commands, 1);
        assert!(step.next_frame.is_none());
        assert_eq!(
            step.events
                .iter()
                .filter_map(|event| match event {
                    GameEvent::FreeRoadBuilt { road, .. } => Some(road.path),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [winning_road]
        );
        assert!(
            !session
                .engine()
                .index()
                .occupied_roads
                .contains(&second_road)
        );
    }
}

#[test]
fn nonwinning_road_building_uses_the_required_number_of_free_roads() {
    for roads in [0, 1, 2] {
        let mut state = game();
        if roads != 0 {
            let [settlement, _, _] = give_three_settlements(&mut state);
            if roads == 2 {
                let seed_road = settlement
                    .paths_arr()
                    .into_iter()
                    .find(|path| state.board.paths().contains(path))
                    .unwrap();
                state
                    .builds
                    .try_init_road(P0, settlement, Road { path: seed_road })
                    .unwrap();
            }
        }
        if roads == 1 {
            let mut collections = state.builds.query().all_builds();
            collections[P0.index()]
                .roads
                .extend(state.board.paths()[..14].iter().map(|&path| Road { path }));
            state.builds = BoardBuildData::from_build_collections(collections);
        }
        assert_eq!(
            legal::required_road_building_count(&state.builds, P0, state.board.paths()),
            roads
        );
        grant_card(&mut state, UsableDevCard::RoadBuild);
        let mut session = GraphSession::from_native(from_game(
            state,
            P0,
            DecisionKind::RegularCommand,
            GameRandom::seeded(0),
        ))
        .unwrap();
        let head = [
            ActionHead::RoadBuildSkip,
            ActionHead::RoadBuildOne,
            ActionHead::RoadBuildPair,
        ][roads];
        let range = head.range();
        let frame = session.frame().unwrap();
        let id = (range.start..range.end())
            .find(|id| frame.mask[*id as usize])
            .unwrap();
        let step = session.step(frame.key, id).unwrap();
        assert_eq!(step.native_commands, 1);
        assert_eq!(step.outcome, None);
        assert_eq!(
            step.events
                .iter()
                .filter(|event| matches!(event, GameEvent::FreeRoadBuilt { .. }))
                .count(),
            roads
        );
    }
}
