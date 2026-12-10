use super::GameEngine;
use crate::{
    dice_roll,
    gameplay::{
        game::{
            command::{InitCommand, RegularCommand},
            decision::{DecisionId, DecisionKind, DecisionLifetime, OpenDecision},
            engine::{decider, lifecycle::EngineState, reducer},
            event::{EventBatch, GameEvent},
            input::{
                DecisionRequest, DecisionResponse, DecisionToken, GameInput, PlayerCommand,
                TradeCommand, TradeResponseCommand,
            },
            output::{CommandRejectionReason, GameOutput},
            projector,
            run::{GameResult, RunOptions},
            state::SetupGameState,
            trade::TradeResponseState,
        },
        primitives::{
            build::{Build, Road},
            dev_card::{DevCardKind, DevCardUsage, UsableDevCard},
            player::PlayerId,
            resource::{Resource, ResourceSet},
            trade::{BankTrade, BankTradeKind, PlayerTrade},
        },
    },
    topology::Hex,
};

const P0: PlayerId = PlayerId::new(0);
const P1: PlayerId = PlayerId::new(1);
const P2: PlayerId = PlayerId::new(2);
const P3: PlayerId = PlayerId::new(3);
fn one_brick() -> ResourceSet {
    ResourceSet {
        brick: 1,
        ..ResourceSet::EMPTY
    }
}

fn give_active_dev_card(
    engine: &mut GameEngine,
    player_id: impl Into<PlayerId>,
    card: UsableDevCard,
) {
    let player_id = player_id.into();
    let active = engine.playing_mut_for_tests();
    active
        .game
        .players
        .get_mut(player_id)
        .dev_cards_add(DevCardKind::Usable(card));
    active
        .game
        .players
        .get_mut(player_id)
        .dev_cards_reset_queue();
}

fn one_wood() -> ResourceSet {
    ResourceSet {
        wood: 1,
        ..ResourceSet::EMPTY
    }
}

fn started_engine() -> (GameEngine, Vec<GameOutput>) {
    let init = SetupGameState::default();
    let mut engine = GameEngine::from_init(init, RunOptions::default());
    let outputs = start_outputs(&mut engine);
    (engine, outputs)
}

fn start_outputs(engine: &mut GameEngine) -> Vec<GameOutput> {
    let transaction = engine.start().expect("start should reduce");
    projector::project_transaction(&transaction).to_vec()
}

fn submit(player_id: PlayerId, decision_id: DecisionId, command: PlayerCommand) -> GameInput {
    GameInput::Submit(DecisionResponse {
        token: DecisionToken {
            id: decision_id,
            player_id,
        },
        command,
    })
}

fn apply_outputs(
    engine: &mut GameEngine,
    input: GameInput,
) -> (Option<GameResult>, Vec<GameOutput>) {
    let transaction = engine.apply(input).expect("submit should reduce");
    (
        engine.result().cloned(),
        projector::project_transaction(&transaction).to_vec(),
    )
}

fn apply_to_sink(
    engine: &mut GameEngine,
    input: GameInput,
    sink: &mut Vec<GameOutput>,
) -> Option<GameResult> {
    let (status, outputs) = apply_outputs(engine, input);
    for output in outputs {
        sink.push(output);
    }
    status
}

fn first_open_decision(outputs: &[GameOutput]) -> DecisionRequest {
    outputs
        .iter()
        .find_map(|output| match output {
            GameOutput::DecisionOpened(decision) => Some(decision.clone()),
            _ => None,
        })
        .expect("engine should open a decision")
}

fn output_event(output: &GameOutput) -> Option<&GameEvent> {
    match output {
        GameOutput::Event(record) => Some(&record.event),
        _ => None,
    }
}

fn output_events(outputs: &[GameOutput]) -> Vec<&GameEvent> {
    outputs.iter().filter_map(output_event).collect()
}

fn add_two_initial_settlements(engine: &mut GameEngine) -> Hex {
    engine.force_playing_for_tests();
    let mut victim_hex = None;

    for player_id in [P0, P1] {
        let state = engine.state();
        let (establishment, road) = state
            .builds
            .query()
            .possible_initial_placements(&state.board, player_id)
            .iter()
            .map(crate::gameplay::game::command::InitialPlacementCommand::as_builds)
            .next()
            .expect("default board should have initial placements");

        if player_id == P1 {
            let state = engine.state();
            let board_hexes = state.board.arrangement.hex_iter().collect::<Vec<_>>();
            victim_hex = establishment
                .vtx
                .as_set()
                .into_iter()
                .find(|hex| *hex != state.board_state.robber_pos && board_hexes.contains(hex));
        }

        engine
            .playing_mut_for_tests()
            .game
            .builds
            .try_init_place(player_id, road, establishment)
            .expect("generated initial placement should be valid");
    }

    victim_hex.expect("victim settlement should touch a non-robber hex")
}

#[test]
fn event_batch_has_extra_inline_capacity() {
    let mut batch = EventBatch::new();

    for _ in 0..32 {
        batch.push(GameEvent::GameStarted);
    }

    assert!(!batch.spilled());
}

#[test]
fn reducer_moves_active_lifecycle_to_finished_result() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());

    reducer::apply_event(
        &mut lifecycle,
        &GameEvent::GameEnded {
            result: crate::gameplay::game::run::GameResult::LimitReached { turns: 0 },
        },
    )
    .unwrap();

    let EngineState::Finished(finished) = lifecycle else {
        panic!("finished event should move active lifecycle to finished");
    };
    assert_eq!(
        finished.result,
        crate::gameplay::game::run::GameResult::LimitReached { turns: 0 }
    );
}

#[test]
fn reducer_replays_initial_placement_event() {
    let init = SetupGameState::default();
    let placement = init
        .builds
        .query()
        .possible_initial_placements(&init.board, 0)
        .into_iter()
        .next()
        .expect("default board should have an initial placement");
    let (settlement, road) = placement.as_builds();
    let mut lifecycle = EngineState::playing(init.finish());

    reducer::apply_event(
        &mut lifecycle,
        &GameEvent::InitialPlacementBuilt {
            player_id: P0,
            settlement: settlement.vtx,
            road,
        },
    )
    .unwrap();

    let EngineState::Playing(active) = &lifecycle else {
        panic!("lifecycle should stay active");
    };
    assert_eq!(active.game.builds.by_player(0).settlements_count(), 1);
    assert_eq!(active.game.builds.by_player(0).roads_count(), 1);
}

#[test]
fn reducer_applies_explicit_resource_distribution_event() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let mut by_player = smallvec::SmallVec::new();
    by_player.push((P0, one_brick()));

    reducer::apply_event(
        &mut lifecycle,
        &GameEvent::ResourcesDistributed { by_player },
    )
    .unwrap();

    let EngineState::Playing(active) = &lifecycle else {
        panic!("lifecycle should stay active");
    };
    assert_eq!(active.game.players.get(0).resources().brick, 1);
    assert_eq!(active.game.bank.resources.brick, 18);
}

#[test]
fn reducer_applies_initial_resource_grant_event() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());

    reducer::apply_event(
        &mut lifecycle,
        &GameEvent::InitialResourcesGranted {
            player_id: P0,
            resources: one_brick(),
        },
    )
    .unwrap();

    let EngineState::Playing(active) = &lifecycle else {
        panic!("lifecycle should stay active");
    };
    assert_eq!(active.game.players.get(0).resources().brick, 1);
    assert_eq!(active.game.bank.resources.brick, 18);
}

#[test]
fn reducer_applies_explicit_resource_stolen_event() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active
        .game
        .transfer_from_bank(Resource::Brick.into(), 1)
        .unwrap();

    reducer::apply_event(
        &mut lifecycle,
        &GameEvent::ResourceStolen {
            player_id: P0,
            robbed_id: P1,
            resource: Resource::Brick,
        },
    )
    .unwrap();

    let EngineState::Playing(active) = &lifecycle else {
        panic!("lifecycle should stay active");
    };
    assert_eq!(active.game.players.get(0).resources().brick, 1);
    assert_eq!(active.game.players.get(1).resources().brick, 0);
}

#[test]
fn reducer_applies_discard_robber_and_turn_events() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active.game.transfer_from_bank(one_brick(), 0).unwrap();
    let target_hex = Hex::new(1, 0);

    reducer::apply_event(
        &mut lifecycle,
        &GameEvent::PlayerDiscarded {
            player_id: P0,
            resources: one_brick(),
        },
    )
    .unwrap();
    reducer::apply_event(
        &mut lifecycle,
        &GameEvent::RobberMoved {
            player_id: P0,
            hex: target_hex,
            robbed_id: None,
        },
    )
    .unwrap();
    reducer::apply_event(
        &mut lifecycle,
        &GameEvent::TurnEnded {
            player_id: P0,
            turn_no: 0,
        },
    )
    .unwrap();

    let EngineState::Playing(active) = &lifecycle else {
        panic!("lifecycle should stay active");
    };
    assert_eq!(active.game.players.get(0).resources().brick, 0);
    assert_eq!(active.game.bank.resources.brick, 19);
    assert_eq!(active.game.board_state.robber_pos, target_hex);
    assert_eq!(active.game.turn.get_turn_index(), 1);
}

#[test]
fn reducer_applies_bank_trade_event_with_exact_exchange() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active
        .game
        .transfer_from_bank(
            ResourceSet {
                brick: 4,
                ..ResourceSet::EMPTY
            },
            0,
        )
        .unwrap();

    reducer::apply_event(
        &mut lifecycle,
        &GameEvent::BankTradeCompleted {
            player_id: P0,
            trade: BankTrade {
                kind: BankTradeKind::BankGeneric,
                give: Resource::Brick,
                take: Resource::Wood,
            },
        },
    )
    .unwrap();

    let EngineState::Playing(active) = &lifecycle else {
        panic!("lifecycle should stay active");
    };
    assert_eq!(active.game.players.get(0).resources().brick, 0);
    assert_eq!(active.game.players.get(0).resources().wood, 1);
}

#[test]
fn decider_start_emits_game_started_and_initial_decision() {
    let lifecycle = EngineState::unstarted(SetupGameState::default());

    let events = decider::decide(&lifecycle, GameInput::Start);

    assert!(matches!(events.as_slice(), [
        GameEvent::GameStarted,
        GameEvent::DecisionOpened(decision),
    ] if decision.player_id() == 0 && matches!(decision.kind(), DecisionKind::InitialSettlement)));
    assert!(!events.spilled());
}

#[test]
fn decider_end_move_emits_turn_transition_events() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let decision = OpenDecision {
        id: crate::gameplay::game::decision::DecisionId(7),
        player_id: P0,
        kind: DecisionKind::RegularCommand,
        lifetime: DecisionLifetime::OneShot,
    };
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active.next_decision_id = 8;
    active.pending.push(decision.clone());

    let events = decider::decide(
        &lifecycle,
        submit(
            P0,
            decision.id(),
            PlayerCommand::Regular(RegularCommand::EndMove),
        ),
    );

    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::DecisionClosed { decision_id },
            GameEvent::TurnEnded {
                player_id: P0,
                turn_no: 0,
            },
            GameEvent::TurnStarted {
                player_id: P1,
                turn_no: 1,
            },
            GameEvent::DecisionOpened(OpenDecision {
                id,
                player_id: P1,
                kind: DecisionKind::InitCommand,
                lifetime: DecisionLifetime::OneShot,
            }),
        ] if *decision_id == decision.id() && id.0 == 8
    ));
}

#[test]
fn decider_valid_bank_trade_emits_trade_and_reopens_regular_decision() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let decision = OpenDecision {
        id: crate::gameplay::game::decision::DecisionId(7),
        player_id: P0,
        kind: DecisionKind::RegularCommand,
        lifetime: DecisionLifetime::OneShot,
    };
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active.next_decision_id = 8;
    active
        .game
        .transfer_from_bank(
            ResourceSet {
                brick: 4,
                ..ResourceSet::EMPTY
            },
            P0,
        )
        .unwrap();
    active.pending.push(decision.clone());
    let trade = BankTrade {
        kind: BankTradeKind::BankGeneric,
        give: Resource::Brick,
        take: Resource::Wood,
    };

    let events = decider::decide(
        &lifecycle,
        submit(
            P0,
            decision.id(),
            PlayerCommand::Regular(RegularCommand::TradeWithBank(trade)),
        ),
    );

    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::DecisionClosed { decision_id },
            GameEvent::BankTradeCompleted {
                player_id: P0,
                trade: emitted,
            },
            GameEvent::DecisionOpened(OpenDecision {
                id,
                player_id: P0,
                kind: DecisionKind::RegularCommand,
                lifetime: DecisionLifetime::OneShot,
            }),
        ] if *decision_id == decision.id()
            && emitted.kind == trade.kind
            && emitted.give == trade.give
            && emitted.take == trade.take
            && id.0 == 8
    ));
}

#[test]
fn decider_valid_build_emits_build_and_reopens_regular_decision() {
    let init = SetupGameState::default();
    let mut game = init.finish();
    let first_placement = game
        .builds
        .query()
        .possible_initial_placements(&game.board, P0)
        .into_iter()
        .next()
        .expect("default board should have an initial placement");
    let (settlement, road) = first_placement.as_builds();
    game.builds
        .try_init_place(P0, road, settlement)
        .expect("initial placement should be valid");
    game.transfer_from_bank(crate::constants::costs::ROAD, P0)
        .unwrap();
    let build = game
        .board
        .paths()
        .iter()
        .copied()
        .map(|path| Build::Road(Road { path }))
        .find(|build| {
            let mut candidate = game.clone();
            candidate.build(P0, *build).is_ok()
        })
        .expect("player should have a valid road extension");
    let mut lifecycle = EngineState::playing(game);
    let decision = OpenDecision {
        id: crate::gameplay::game::decision::DecisionId(7),
        player_id: P0,
        kind: DecisionKind::RegularCommand,
        lifetime: DecisionLifetime::OneShot,
    };
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active.next_decision_id = 8;
    active.pending.push(decision.clone());

    let events = decider::decide(
        &lifecycle,
        submit(
            P0,
            decision.id(),
            PlayerCommand::Regular(RegularCommand::Build(build)),
        ),
    );

    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::DecisionClosed { decision_id },
            GameEvent::Built {
                player_id: P0,
                build: emitted,
            },
            GameEvent::DecisionOpened(OpenDecision {
                id,
                player_id: P0,
                kind: DecisionKind::RegularCommand,
                lifetime: DecisionLifetime::OneShot,
            }),
        ] if *decision_id == decision.id()
            && matches!((emitted, build), (Build::Road(left), Build::Road(right)) if left.path == right.path)
            && id.0 == 8
    ));
}

#[test]
fn decider_roll_dice_harvest_emits_complete_facts() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let decision = OpenDecision {
        id: crate::gameplay::game::decision::DecisionId(7),
        player_id: P0,
        kind: DecisionKind::InitCommand,
        lifetime: DecisionLifetime::OneShot,
    };
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active.next_decision_id = 8;
    active.pending.push(decision.clone());

    let events = decider::decide_with_context(
        &lifecycle,
        submit(
            P0,
            decision.id(),
            PlayerCommand::InitCommand(crate::gameplay::game::command::InitCommand::RollDice),
        ),
        decider::DecisionContext {
            domestic_trade_enabled: true,
            max_turns: None,
            max_invalid_actions: None,
            dice_roll: Some(dice_roll!(8)),
            stolen_resource: None,
        },
    );

    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::DecisionClosed { decision_id },
            GameEvent::DiceRolled {
                player_id: P0,
                value,
            },
            GameEvent::ResourcesDistributed { .. },
            GameEvent::DecisionOpened(OpenDecision {
                id,
                player_id: P0,
                kind: DecisionKind::PostDiceCommand,
                lifetime: DecisionLifetime::OneShot,
            }),
        ] if *decision_id == decision.id() && *value == dice_roll!(8) && id.0 == 8
    ));
}

#[test]
fn decider_roll_dice_seven_opens_discard_or_robber_decision() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let decision = OpenDecision {
        id: crate::gameplay::game::decision::DecisionId(7),
        player_id: P0,
        kind: DecisionKind::InitCommand,
        lifetime: DecisionLifetime::OneShot,
    };
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active.next_decision_id = 8;
    active.pending.push(decision.clone());

    let events = decider::decide_with_context(
        &lifecycle,
        submit(
            P0,
            decision.id(),
            PlayerCommand::InitCommand(InitCommand::RollDice),
        ),
        decider::DecisionContext {
            domestic_trade_enabled: true,
            max_turns: None,
            max_invalid_actions: None,
            dice_roll: Some(dice_roll!(7)),
            stolen_resource: None,
        },
    );

    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::DecisionClosed { decision_id },
            GameEvent::DiceRolled {
                player_id: P0,
                value,
            },
            GameEvent::DecisionOpened(OpenDecision {
                id,
                player_id: P0,
                kind: DecisionKind::MoveRobber,
                lifetime: DecisionLifetime::OneShot,
            }),
        ] if *decision_id == decision.id() && *value == dice_roll!(7) && id.0 == 8
    ));
}

#[test]
fn decider_buy_dev_card_emits_private_draw_fact_and_reopens_regular_decision() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let decision = OpenDecision {
        id: crate::gameplay::game::decision::DecisionId(7),
        player_id: P0,
        kind: DecisionKind::RegularCommand,
        lifetime: DecisionLifetime::OneShot,
    };
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active.next_decision_id = 8;
    active
        .game
        .transfer_from_bank(crate::constants::costs::DEV_CARD, P0)
        .unwrap();
    active.game.bank.dev_cards = vec![DevCardKind::VictoryPoint];
    active.pending.push(decision.clone());

    let events = decider::decide(
        &lifecycle,
        submit(
            P0,
            decision.id(),
            PlayerCommand::Regular(RegularCommand::BuyDevCard),
        ),
    );

    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::DecisionClosed { decision_id },
            GameEvent::DevCardBought { player_id: P0 },
            GameEvent::DevCardDrawn {
                player_id: P0,
                card: DevCardKind::VictoryPoint,
            },
            GameEvent::DecisionOpened(OpenDecision {
                id,
                player_id: P0,
                kind: DecisionKind::RegularCommand,
                lifetime: DecisionLifetime::OneShot,
            }),
        ] if *decision_id == decision.id() && id.0 == 8
    ));
}

#[test]
fn decider_use_dev_card_emits_usage_and_post_dev_card_decision() {
    let mut lifecycle = EngineState::playing(SetupGameState::default().finish());
    let decision = OpenDecision {
        id: crate::gameplay::game::decision::DecisionId(7),
        player_id: P0,
        kind: DecisionKind::InitCommand,
        lifetime: DecisionLifetime::OneShot,
    };
    let EngineState::Playing(active) = &mut lifecycle else {
        panic!("lifecycle should be active");
    };
    active.next_decision_id = 8;
    active
        .game
        .players
        .get_mut(P0)
        .dev_cards_add(DevCardKind::Usable(UsableDevCard::YearOfPlenty));
    active.game.players.get_mut(P0).dev_cards_reset_queue();
    active.pending.push(decision.clone());
    let usage = DevCardUsage::YearOfPlenty([Resource::Brick, Resource::Wood]);

    let events = decider::decide(
        &lifecycle,
        submit(
            P0,
            decision.id(),
            PlayerCommand::InitCommand(crate::gameplay::game::command::InitCommand::UseDevCard(
                usage,
            )),
        ),
    );

    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::DecisionClosed { decision_id },
            GameEvent::DevCardUsed {
                player_id: P0,
                usage: emitted,
            },
            GameEvent::DecisionOpened(OpenDecision {
                id,
                player_id: P0,
                kind: DecisionKind::PostDevCardCommand,
                lifetime: DecisionLifetime::OneShot,
            }),
        ] if *decision_id == decision.id() && *emitted == usage && id.0 == 8
    ));
}

#[test]
fn regular_phase_dev_card_can_be_used_after_bank_trade() {
    let mut engine = GameEngine::from_init(SetupGameState::default(), RunOptions::default());
    engine.force_playing_for_tests();
    engine.test_give_resources(
        P0,
        ResourceSet {
            ore: 4,
            ..ResourceSet::EMPTY
        },
    );
    give_active_dev_card(&mut engine, P0, UsableDevCard::Monopoly);

    let trade_decision = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
    let (_, trade_outputs) = apply_outputs(
        &mut engine,
        submit(
            P0,
            trade_decision.id(),
            PlayerCommand::Regular(RegularCommand::TradeWithBank(BankTrade {
                give: Resource::Ore,
                take: Resource::Brick,
                kind: BankTradeKind::BankGeneric,
            })),
        ),
    );
    let regular_decision = first_open_decision(&trade_outputs);

    let usage = DevCardUsage::Monopoly(Resource::Brick);
    let (_, outputs) = apply_outputs(
        &mut engine,
        submit(
            P0,
            regular_decision.id(),
            PlayerCommand::Regular(RegularCommand::UseDevCard(usage)),
        ),
    );

    assert!(output_events(&outputs).iter().any(|event| {
        matches!(
            event,
            GameEvent::DevCardUsed {
                player_id: P0,
                usage: emitted,
            } if *emitted == usage
        )
    }));
    assert!(outputs.iter().any(|output| {
        matches!(
            output,
            GameOutput::DecisionOpened(decision)
                if decision.player_id() == P0
                    && decision.kind() == DecisionKind::RegularCommand
        )
    }));
}

#[test]
fn regular_phase_knight_steals_after_bank_trade() {
    let mut engine = GameEngine::from_init(SetupGameState::default(), RunOptions::default());
    let victim_hex = add_two_initial_settlements(&mut engine);
    engine.test_give_resources(
        P0,
        ResourceSet {
            ore: 4,
            ..ResourceSet::EMPTY
        },
    );
    engine.test_give_resources(P1, Resource::Brick.into());
    give_active_dev_card(&mut engine, P0, UsableDevCard::Knight);

    let trade_decision = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
    let (_, trade_outputs) = apply_outputs(
        &mut engine,
        submit(
            P0,
            trade_decision.id(),
            PlayerCommand::Regular(RegularCommand::TradeWithBank(BankTrade {
                give: Resource::Ore,
                take: Resource::Wood,
                kind: BankTradeKind::BankGeneric,
            })),
        ),
    );
    let regular_decision = first_open_decision(&trade_outputs);

    let usage = DevCardUsage::Knight {
        rob_hex: victim_hex,
        robbed_id: Some(P1),
    };
    let (_, outputs) = apply_outputs(
        &mut engine,
        submit(
            P0,
            regular_decision.id(),
            PlayerCommand::Regular(RegularCommand::UseDevCard(usage)),
        ),
    );

    assert!(output_events(&outputs).iter().any(|event| {
        matches!(
            event,
            GameEvent::RobberMoved {
                player_id: P0,
                hex,
                robbed_id: Some(P1),
            } if *hex == victim_hex
        )
    }));
    assert!(output_events(&outputs).iter().any(|event| {
        matches!(
            event,
            GameEvent::ResourceStolen {
                player_id: P0,
                robbed_id: P1,
                resource: Resource::Brick
            }
        )
    }));
    assert_eq!(engine.state().board_state.robber_pos, victim_hex);
}

#[test]
fn second_dev_card_in_same_turn_is_rejected_with_specific_reason() {
    let mut engine = GameEngine::from_init(SetupGameState::default(), RunOptions::default());
    engine.force_playing_for_tests();
    give_active_dev_card(&mut engine, P0, UsableDevCard::Monopoly);
    give_active_dev_card(&mut engine, P0, UsableDevCard::YearOfPlenty);

    let first_decision = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
    let (_, first_outputs) = apply_outputs(
        &mut engine,
        submit(
            P0,
            first_decision.id(),
            PlayerCommand::Regular(RegularCommand::UseDevCard(DevCardUsage::Monopoly(
                Resource::Brick,
            ))),
        ),
    );
    let second_decision = first_open_decision(&first_outputs);

    let (_, outputs) = apply_outputs(
        &mut engine,
        submit(
            P0,
            second_decision.id(),
            PlayerCommand::Regular(RegularCommand::UseDevCard(DevCardUsage::YearOfPlenty([
                Resource::Brick,
                Resource::Wood,
            ]))),
        ),
    );

    assert!(outputs.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                reason: CommandRejectionReason::IllegalCommand(reason),
                ..
            } if reason == "development card already used this turn"
        )
    }));
}

#[test]
fn dev_card_use_resets_on_next_turn() {
    let mut engine = GameEngine::from_init(SetupGameState::default(), RunOptions::default());
    engine.force_playing_for_tests();
    give_active_dev_card(&mut engine, P0, UsableDevCard::Monopoly);
    give_active_dev_card(&mut engine, P0, UsableDevCard::YearOfPlenty);

    let first_decision = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
    let (_, first_outputs) = apply_outputs(
        &mut engine,
        submit(
            P0,
            first_decision.id(),
            PlayerCommand::Regular(RegularCommand::UseDevCard(DevCardUsage::Monopoly(
                Resource::Brick,
            ))),
        ),
    );
    assert!(first_open_decision(&first_outputs).kind() == DecisionKind::RegularCommand);
    assert!(engine.dev_card_used_this_turn());
    reducer::apply_event(
        &mut engine.core,
        &GameEvent::TurnStarted {
            player_id: P0,
            turn_no: 99,
        },
    )
    .expect("turn start should reset per-turn dev-card state");
    assert!(!engine.dev_card_used_this_turn());
    let next_p0 = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);

    let (_, outputs) = apply_outputs(
        &mut engine,
        submit(
            P0,
            next_p0.id(),
            PlayerCommand::Regular(RegularCommand::UseDevCard(DevCardUsage::YearOfPlenty([
                Resource::Brick,
                Resource::Wood,
            ]))),
        ),
    );

    assert!(output_events(&outputs).iter().any(|event| {
        matches!(
            event,
            GameEvent::DevCardUsed {
                player_id: P0,
                usage: DevCardUsage::YearOfPlenty(_)
            }
        )
    }));
}

#[test]
fn start_opens_one_shot_init_decision() {
    let (_engine, outputs) = started_engine();

    let decision = first_open_decision(&outputs);

    assert_eq!(decision.player_id(), 0);
    assert!(matches!(decision.kind(), DecisionKind::InitialSettlement));
}

#[test]
fn start_updates_reducer_lifecycle_mirror() {
    let (engine, outputs) = started_engine();
    let decision = first_open_decision(&outputs);

    let EngineState::Setup(active) = engine.lifecycle() else {
        panic!("started engine should have setup lifecycle");
    };

    assert!(active.pending.get(decision.id()).is_some());
    assert_eq!(active.next_decision_id, decision.id().0 + 1);
}

#[test]
fn start_event_outputs_preserve_domain_event_order() {
    let (_engine, outputs) = started_engine();
    let events = outputs
        .iter()
        .filter_map(|output| match output {
            GameOutput::Event(record) => Some(&record.event),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::GameStarted,
            GameEvent::DecisionOpened(OpenDecision {
                player_id: P0,
                kind: DecisionKind::InitialSettlement,
                ..
            }),
        ]
    ));
}

#[test]
fn start_emits_domain_decision_opened_event() {
    let (_engine, outputs) = started_engine();

    assert!(outputs.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::DecisionOpened(decision))
                if decision.player_id() == 0 && matches!(decision.kind(), DecisionKind::InitialSettlement)
        )
    }));
}

#[test]
fn characterization_start_event_order_is_stable() {
    let (_engine, outputs) = started_engine();
    let events = output_events(&outputs);

    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::GameStarted,
            GameEvent::DecisionOpened(OpenDecision {
                player_id: P0,
                kind: DecisionKind::InitialSettlement,
                ..
            }),
        ]
    ));
}

#[test]
fn characterization_bank_trade_event_follows_decision_close() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(
        0,
        ResourceSet {
            brick: 4,
            ..ResourceSet::EMPTY
        },
    );
    let decision = engine.open_decision_for_test(0, DecisionKind::RegularCommand);
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            decision.id(),
            PlayerCommand::Regular(RegularCommand::TradeWithBank(BankTrade {
                kind: BankTradeKind::BankGeneric,
                give: Resource::Brick,
                take: Resource::Wood,
            })),
        ),
        &mut sink,
    );

    let events = output_events(sink.as_slice());
    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::DecisionClosed { decision_id },
            GameEvent::BankTradeCompleted { player_id: P0, .. },
            GameEvent::DecisionOpened(OpenDecision {
                player_id: P0,
                kind: DecisionKind::RegularCommand,
                ..
            }),
        ] if *decision_id == decision.id()
    ));
}

#[test]
fn characterization_trade_commit_event_order_closes_session_then_reopens_regular_decision() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(0, one_brick());
    engine.test_give_resources(1, one_wood());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let offer = engine.test_trade_original_offer(session);
    engine.test_set_trade_response_accept(session, 1, offer);
    let owner = engine.open_decision_for_test(0, DecisionKind::TradeOwnerAction { session });
    let peer = engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Commit { offer_id: offer }),
        ),
        &mut sink,
    );

    let events = output_events(sink.as_slice());
    assert!(matches!(
        events.as_slice(),
        [
            GameEvent::DecisionClosed { decision_id: owner_closed },
            GameEvent::DecisionClosed { decision_id: peer_closed },
            GameEvent::TradeCompleted { session_id, proposer_id: P0, peer_id: P1, .. },
            GameEvent::DecisionOpened(OpenDecision {
                player_id: P0,
                kind: DecisionKind::RegularCommand,
                ..
            }),
        ] if *owner_closed == owner.id && *peer_closed == peer.id && *session_id == session
    ));
    assert!(sink.as_slice().iter().any(|output| {
        matches!(output, GameOutput::DecisionClosed { decision_id } if *decision_id == owner.id)
    }));
    assert!(sink.as_slice().iter().any(|output| {
        matches!(output, GameOutput::DecisionClosed { decision_id } if *decision_id == peer.id)
    }));
}

#[test]
fn wrong_player_is_rejected_without_closing_decision() {
    let (mut engine, outputs) = started_engine();
    let decision = first_open_decision(&outputs);
    let mut sink = Vec::new();

    let status = apply_to_sink(
        &mut engine,
        submit(
            P1,
            decision.id(),
            PlayerCommand::MoveRobber(crate::gameplay::game::command::MoveRobberCommand(Hex::new(
                0, 0,
            ))),
        ),
        &mut sink,
    );

    assert!(status.is_none());
    assert!(sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::WrongPlayer { expected: P0 },
            } if token.player_id == P1 && token.id == decision.id()
        )
    }));
}

#[test]
fn wrong_player_rejection_emits_domain_command_rejected_event() {
    let (mut engine, outputs) = started_engine();
    let decision = first_open_decision(&outputs);
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P1,
            decision.id(),
            PlayerCommand::MoveRobber(crate::gameplay::game::command::MoveRobberCommand(Hex::new(
                0, 0,
            ))),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::CommandRejected {
                token,
                reason: CommandRejectionReason::WrongPlayer { expected: P0 },
                counts_toward_limit: false,
            }) if token.player_id == P1 && token.id == decision.id()
        )
    }));
}

#[test]
fn stale_decision_is_rejected_after_one_shot_closes() {
    let (mut engine, outputs) = started_engine();
    let decision = first_open_decision(&outputs);
    let placement = engine
        .legal_initial_placements(P0)
        .into_iter()
        .next()
        .expect("default board should have an initial placement");
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            decision.id(),
            PlayerCommand::InitialSettlement(placement.settlement_pos()),
        ),
        &mut sink,
    );
    let mut stale_sink = Vec::new();
    apply_to_sink(
        &mut engine,
        submit(
            P0,
            decision.id(),
            PlayerCommand::InitialSettlement(placement.settlement_pos()),
        ),
        &mut stale_sink,
    );

    assert!(stale_sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::StaleDecision,
            } if token.player_id == P0 && token.id == decision.id()
        )
    }));
}

#[test]
fn buying_dev_card_emits_private_drawn_card_event() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(
        0,
        ResourceSet {
            wheat: 1,
            sheep: 1,
            ore: 1,
            ..ResourceSet::EMPTY
        },
    );
    engine.playing_mut_for_tests().game.bank.dev_cards = vec![DevCardKind::VictoryPoint];
    let decision = engine.open_decision_for_test(0, DecisionKind::RegularCommand);
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            decision.id(),
            PlayerCommand::Regular(crate::gameplay::game::command::RegularCommand::BuyDevCard),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::DevCardDrawn {
                player_id: P0,
                card: DevCardKind::VictoryPoint
            })
        )
    }));
}

#[test]
fn moving_robber_emits_stolen_resource_event() {
    let (mut engine, _outputs) = started_engine();
    let victim_hex = add_two_initial_settlements(&mut engine);
    engine.test_give_resources(1, Resource::Brick.into());
    let decision = engine.open_decision_for_test(0, DecisionKind::MoveRobber);
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            decision.id(),
            PlayerCommand::MoveRobber(crate::gameplay::game::command::MoveRobberCommand(
                victim_hex,
            )),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::ResourceStolen {
                player_id: P0,
                robbed_id: P1,
                resource: Resource::Brick,
            })
        )
    }));
}

#[test]
fn disabled_domestic_trade_rejects_all_command_forms_without_changing_the_match() {
    let mut engine = GameEngine::new_with_options(
        SetupGameState::default().finish(),
        RunOptions {
            domestic_trade_enabled: Some(false),
            max_invalid_actions: Some(1),
            ..RunOptions::default()
        },
    );
    engine.test_give_resources(P0, one_brick());
    engine.test_give_resources(P1, one_wood());
    let offer = PlayerTrade {
        give: one_brick(),
        take: one_wood(),
    };
    let regular = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
    let post_dice = engine.open_decision_for_test(P0, DecisionKind::PostDiceCommand);
    let before = serde_json::to_value(engine.snapshot()).unwrap();

    use crate::gameplay::game::{command::PostDiceCommand, trade::TradeOfferId};
    for (decision, command) in [
        (
            regular.id,
            PlayerCommand::Regular(RegularCommand::OfferTrade(offer)),
        ),
        (
            regular.id,
            PlayerCommand::Trade(TradeCommand::Propose { offer }),
        ),
        (
            post_dice.id,
            PlayerCommand::PostDice(PostDiceCommand::RegularCommand(RegularCommand::OfferTrade(
                offer,
            ))),
        ),
        (
            regular.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Reject)),
        ),
        (
            regular.id,
            PlayerCommand::Trade(TradeCommand::Commit {
                offer_id: TradeOfferId(0),
            }),
        ),
        (regular.id, PlayerCommand::Trade(TradeCommand::Cancel)),
    ] {
        let transaction = engine.apply(submit(P0, decision, command)).unwrap();
        assert!(matches!(
            transaction.events.as_slice(),
            [GameEvent::CommandRejected {
                reason: CommandRejectionReason::IllegalCommand(reason),
                counts_toward_limit: false,
                ..
            }] if reason == "domestic trade is disabled"
        ));
        assert_eq!(serde_json::to_value(engine.snapshot()).unwrap(), before);
    }

    let board = engine.table().board.clone();
    let snapshot = serde_json::from_value(before).unwrap();
    let restored =
        GameEngine::from_snapshot(snapshot, board.clone(), RunOptions::default()).unwrap();
    assert!(!restored.domestic_trade_enabled());
    let mismatch = GameEngine::from_snapshot(
        restored.snapshot(),
        board,
        RunOptions {
            domestic_trade_enabled: Some(true),
            ..RunOptions::default()
        },
    );
    assert!(matches!(
        mismatch,
        Err(super::EngineError::DomesticTradeProfileMismatch {
            snapshot: false,
            requested: true
        })
    ));
}

#[test]
fn enabled_domestic_trade_resumes_an_open_offer_and_commits_it() {
    let mut engine = GameEngine::new_with_options(
        SetupGameState::default().finish(),
        RunOptions {
            domestic_trade_enabled: Some(true),
            ..RunOptions::default()
        },
    );
    engine.test_give_resources(P0, one_brick());
    engine.test_give_resources(P1, one_wood());
    let regular = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
    let offer = PlayerTrade {
        give: one_brick(),
        take: one_wood(),
    };
    engine
        .apply(submit(
            P0,
            regular.id,
            PlayerCommand::Trade(TradeCommand::Propose { offer }),
        ))
        .unwrap();

    let expected_decisions: Vec<_> = engine.pending_decisions().cloned().collect();
    let serialized = serde_json::to_vec(&engine.snapshot()).unwrap();
    let snapshot = serde_json::from_slice(&serialized).unwrap();
    let mut restored = GameEngine::from_snapshot(
        snapshot,
        engine.table().board.clone(),
        RunOptions::default(),
    )
    .unwrap();
    assert!(restored.domestic_trade_enabled());
    assert_eq!(
        restored.pending_decisions().cloned().collect::<Vec<_>>(),
        expected_decisions
    );
    let session = restored.trade_sessions()[0].id;
    let offer_id = restored.test_trade_original_offer(session);
    let peer = expected_decisions
        .iter()
        .find(|decision| decision.player_id == P1)
        .unwrap();
    let owner = expected_decisions
        .iter()
        .find(|decision| decision.player_id == P0)
        .unwrap();
    restored
        .apply(submit(
            P1,
            peer.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Accept {
                offer_id,
            })),
        ))
        .unwrap();
    let committed = restored
        .apply(submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Commit { offer_id }),
        ))
        .unwrap();
    assert!(
        committed
            .events
            .iter()
            .any(|event| matches!(event, GameEvent::TradeCompleted { .. }))
    );
    assert_eq!(*restored.table().players.get(P0).resources(), one_wood());
    assert_eq!(*restored.table().players.get(P1).resources(), one_brick());
}

#[test]
fn bank_and_port_trades_use_the_same_rates_in_both_profiles() {
    use crate::gameplay::primitives::PortKind;
    for domestic_trade_enabled in [true, false] {
        for (kind, rate, port) in [
            (BankTradeKind::BankGeneric, 4, None),
            (BankTradeKind::PortGeneric, 3, Some(PortKind::Universal)),
            (
                BankTradeKind::PortSpecific,
                2,
                Some(PortKind::Special(Resource::Brick)),
            ),
        ] {
            let mut game = SetupGameState::default().finish();
            if let Some(port) = port {
                let (&pos, _) = game
                    .board
                    .ports_intersection()
                    .iter()
                    .find(|(_, value)| **value == port)
                    .unwrap();
                game.builds.try_init_settlement(P0, pos).unwrap();
            }
            let mut engine = GameEngine::new_with_options(
                game,
                RunOptions {
                    domestic_trade_enabled: Some(domestic_trade_enabled),
                    ..RunOptions::default()
                },
            );
            engine.test_give_resources(
                P0,
                ResourceSet {
                    brick: rate,
                    ..ResourceSet::EMPTY
                },
            );
            let regular = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
            let trade = BankTrade {
                kind,
                give: Resource::Brick,
                take: Resource::Wood,
            };
            let result = engine
                .apply(submit(
                    P0,
                    regular.id,
                    PlayerCommand::Regular(RegularCommand::TradeWithBank(trade)),
                ))
                .unwrap();
            assert!(
                result
                    .events
                    .iter()
                    .any(|event| matches!(event, GameEvent::BankTradeCompleted { .. }))
            );
            assert_eq!(*engine.table().players.get(P0).resources(), one_wood());
        }
    }
}

#[test]
fn reusable_trade_response_decision_can_be_updated_until_session_closes() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(0, one_brick());
    engine.test_give_resources(1, one_wood());

    let mut sink = Vec::new();
    let owner_decision = engine.open_decision_for_test(0, DecisionKind::RegularCommand);
    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner_decision.id(),
            PlayerCommand::Trade(TradeCommand::Propose {
                offer: PlayerTrade {
                    give: one_brick(),
                    take: one_wood(),
                },
            }),
        ),
        &mut sink,
    );

    let response_decision = sink
        .as_slice()
        .iter()
        .find_map(|output| match output {
            GameOutput::DecisionOpened(decision)
                if decision.player_id() == 1
                    && matches!(decision.kind(), DecisionKind::TradeResponse { .. }) =>
            {
                Some(decision.clone())
            }
            _ => None,
        })
        .expect("trade should open response decision for peer");

    let mut update_sink = Vec::new();
    apply_to_sink(
        &mut engine,
        submit(
            P1,
            response_decision.id(),
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Accept {
                offer_id: 0.into(),
            })),
        ),
        &mut update_sink,
    );
    apply_to_sink(
        &mut engine,
        submit(
            P1,
            response_decision.id(),
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Reject)),
        ),
        &mut update_sink,
    );

    let updates = update_sink
        .into_iter()
        .filter(|output| {
            matches!(
                output_event(output),
                Some(GameEvent::TradeResponseUpdated { .. })
            )
        })
        .count();
    assert_eq!(updates, 2);
}

#[test]
fn trade_commit_revalidates_resources_and_rejects_missing_resources() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(0, one_brick());
    engine.test_give_resources(1, one_wood());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let offer = engine.test_trade_original_offer(session);
    engine.test_set_trade_response_accept(session, 1, offer);
    engine.test_take_resources(1, one_wood());
    let owner = engine.open_decision_for_test(0, DecisionKind::TradeOwnerAction { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Commit { offer_id: offer }),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::IllegalCommand(_),
                ..
            } if token.player_id == P0
        )
    }));
}

#[test]
fn same_resource_on_both_sides_is_rejected() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    let owner = engine.open_decision_for_test(0, DecisionKind::RegularCommand);
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Propose {
                offer: PlayerTrade {
                    give: one_brick(),
                    take: one_brick(),
                },
            }),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                reason: CommandRejectionReason::IllegalCommand(_),
                ..
            }
        )
    }));
}

#[test]
fn player_trade_with_empty_side_is_rejected() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(0, one_brick());
    let owner = engine.open_decision_for_test(0, DecisionKind::RegularCommand);
    let mut empty_give_sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Propose {
                offer: PlayerTrade {
                    give: ResourceSet::EMPTY,
                    take: one_wood(),
                },
            }),
        ),
        &mut empty_give_sink,
    );

    assert!(empty_give_sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::IllegalCommand(_),
                ..
            } if token.player_id == P0 && token.id == owner.id
        )
    }));
    assert!(
        !empty_give_sink
            .iter()
            .any(|output| matches!(output_event(output), Some(GameEvent::TradeOpened { .. })))
    );

    let mut empty_take_sink = Vec::new();
    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Propose {
                offer: PlayerTrade {
                    give: one_brick(),
                    take: ResourceSet::EMPTY,
                },
            }),
        ),
        &mut empty_take_sink,
    );

    assert!(empty_take_sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::IllegalCommand(_),
                ..
            } if token.player_id == P0 && token.id == owner.id
        )
    }));
    assert!(
        !empty_take_sink
            .iter()
            .any(|output| matches!(output_event(output), Some(GameEvent::TradeOpened { .. })))
    );
}

#[test]
fn active_player_cannot_open_trade_without_give_resources() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    let owner = engine.open_decision_for_test(0, DecisionKind::RegularCommand);
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Propose {
                offer: PlayerTrade {
                    give: one_brick(),
                    take: one_wood(),
                },
            }),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::IllegalCommand(_),
                ..
            } if token.player_id == P0 && token.id == owner.id
        )
    }));
    assert!(
        !sink
            .iter()
            .any(|output| { matches!(output_event(output), Some(GameEvent::TradeOpened { .. })) })
    );
}

#[test]
fn player_can_reject_trade() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let response = engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P1,
            response.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Reject)),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeResponseUpdated {
                session_id,
                player_id: P1,
                response: crate::gameplay::game::trade::TradeResponseState::Rejected,
            }) if *session_id == session
        )
    }));
}

#[test]
fn player_cannot_accept_trade_without_required_resources() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(0, one_brick());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let offer = engine.test_trade_original_offer(session);
    let response = engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P1,
            response.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Accept {
                offer_id: offer,
            })),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::IllegalCommand(_),
            } if token.player_id == P1 && token.id == response.id
        )
    }));
    assert!(!sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeResponseUpdated {
                session_id,
                player_id: P1,
                response: crate::gameplay::game::trade::TradeResponseState::Accepted { .. },
            }) if *session_id == session
        )
    }));
}

#[test]
fn player_can_counter_trade() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(1, one_wood());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let response = engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P1,
            response.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Counter {
                offer: PlayerTrade {
                    give: one_wood(),
                    take: one_brick(),
                },
            })),
        ),
        &mut sink,
    );

    let outputs = sink;
    assert!(outputs.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeOfferAdded {
                session_id,
                player_id: P1,
                ..
            }) if *session_id == session
        )
    }));
    assert!(outputs.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeResponseUpdated {
                session_id,
                player_id: P1,
                response: crate::gameplay::game::trade::TradeResponseState::Countered { .. },
            }) if *session_id == session
        )
    }));
}

#[test]
fn player_cannot_counter_trade_without_give_resources() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let response = engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P1,
            response.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Counter {
                offer: PlayerTrade {
                    give: one_wood(),
                    take: one_brick(),
                },
            })),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::IllegalCommand(_),
            } if token.player_id == P1 && token.id == response.id
        )
    }));
    assert!(!sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeOfferAdded {
                session_id,
                player_id: P1,
                ..
            }) if *session_id == session
        )
    }));
}

#[test]
fn active_player_can_commit_counter_offer() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(0, one_brick());
    engine.test_give_resources(1, one_wood());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: ResourceSet::from(Resource::Ore),
        },
    );
    let response = engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let mut counter_sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P1,
            response.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Counter {
                offer: PlayerTrade {
                    give: one_wood(),
                    take: one_brick(),
                },
            })),
        ),
        &mut counter_sink,
    );
    let counter_offer = counter_sink
        .iter()
        .find_map(|output| match output_event(output) {
            Some(GameEvent::TradeOfferAdded { offer_id, .. }) => Some(*offer_id),
            _ => None,
        })
        .expect("countering should add offer");
    let owner = engine.open_decision_for_test(0, DecisionKind::TradeOwnerAction { session });

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Commit {
                offer_id: counter_offer,
            }),
        ),
        &mut Vec::new(),
    );

    assert_eq!(*engine.state().players.get(0).resources(), one_wood());
    assert_eq!(*engine.state().players.get(1).resources(), one_brick());
}

#[test]
fn active_player_can_reject_counter_offer_and_close_trade() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(1, one_wood());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: ResourceSet::from(Resource::Ore),
        },
    );
    let response = engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let mut counter_sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P1,
            response.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Counter {
                offer: PlayerTrade {
                    give: one_wood(),
                    take: one_brick(),
                },
            })),
        ),
        &mut counter_sink,
    );
    let counter_offer = counter_sink
        .iter()
        .find_map(|output| match output_event(output) {
            Some(GameEvent::TradeOfferAdded { offer_id, .. }) => Some(*offer_id),
            _ => None,
        })
        .expect("countering should add offer");
    let owner = engine.open_decision_for_test(0, DecisionKind::TradeOwnerAction { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Reject {
                offer_id: counter_offer,
            }),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeResponseUpdated {
                session_id,
                player_id: P1,
                response: crate::gameplay::game::trade::TradeResponseState::Rejected,
            }) if *session_id == session
        )
    }));
    assert!(sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeCancelled { session_id, .. }) if *session_id == session
        )
    }));
}

#[test]
fn active_player_can_commit_accepted_offer() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(0, one_brick());
    engine.test_give_resources(1, one_wood());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let offer = engine.test_trade_original_offer(session);
    engine.test_set_trade_response_accept(session, 1, offer);
    let owner = engine.open_decision_for_test(0, DecisionKind::TradeOwnerAction { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Commit { offer_id: offer }),
        ),
        &mut sink,
    );

    assert_eq!(*engine.state().players.get(0).resources(), one_wood());
    assert_eq!(*engine.state().players.get(1).resources(), one_brick());
    assert!(sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeCompleted {
                session_id,
                proposer_id: P0,
                peer_id: P1,
                offer_id: completed,
                ..
            }) if *session_id == session && *completed == offer
        )
    }));
}

#[test]
fn active_player_can_cancel_trade_and_close_trade_decisions() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let owner = engine.open_decision_for_test(0, DecisionKind::TradeOwnerAction { session });
    let peer = engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(P0, owner.id, PlayerCommand::Trade(TradeCommand::Cancel)),
        &mut sink,
    );

    let outputs = sink;
    assert!(outputs.iter().any(|output| {
        matches!(
            output,
            GameOutput::DecisionClosed { decision_id } if *decision_id == owner.id
        )
    }));
    assert!(outputs.iter().any(|output| {
        matches!(
            output,
            GameOutput::DecisionClosed { decision_id } if *decision_id == peer.id
        )
    }));
    assert!(outputs.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeCancelled {
                session_id,
                proposer_id: P0,
            }) if *session_id == session
        )
    }));
}

#[test]
fn active_player_can_add_another_prime_offer_to_open_trade() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(0, one_brick());
    engine.test_give_resources(1, one_wood());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let owner = engine.open_decision_for_test(0, DecisionKind::TradeOwnerAction { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Propose {
                offer: PlayerTrade {
                    give: one_brick(),
                    take: one_wood(),
                },
            }),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeOfferAdded {
                session_id,
                player_id: P0,
                offer_id,
                ..
            }) if *session_id == session && offer_id.0 == 1
        )
    }));
    assert!(sink.iter().any(|output| {
        matches!(
            output_event(output),
            Some(GameEvent::TradeResponseUpdated {
                session_id,
                player_id: P1,
                response: TradeResponseState::Waiting,
            }) if *session_id == session
        )
    }));
}

#[test]
fn active_player_reprompts_trade_participants_after_new_prime_offer() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(0, one_brick());
    engine.test_give_resources(1, one_wood());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let owner = engine.open_decision_for_test(0, DecisionKind::TradeOwnerAction { session });
    let peer_1 = engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let peer_2 = engine.open_decision_for_test(2, DecisionKind::TradeResponse { session });
    let peer_3 = engine.open_decision_for_test(3, DecisionKind::TradeResponse { session });
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P0,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Propose {
                offer: PlayerTrade {
                    give: one_brick(),
                    take: one_wood(),
                },
            }),
        ),
        &mut sink,
    );

    for decision in [owner, peer_1, peer_2, peer_3] {
        assert!(sink.iter().any(|output| {
            matches!(
                output,
                GameOutput::DecisionClosed { decision_id } if *decision_id == decision.id
            )
        }));
    }

    for player_id in [P1, P2, P3] {
        assert!(sink.iter().any(|output| {
            matches!(
                output,
                GameOutput::DecisionOpened(decision)
                    if decision.player_id() == player_id
                        && decision.kind() == DecisionKind::TradeResponse { session }
            )
        }));
    }

    assert!(sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::DecisionOpened(decision)
                if decision.player_id() == P0
                    && decision.kind() == DecisionKind::TradeOwnerAction { session }
        )
    }));
}

#[test]
fn player_cannot_accept_another_players_counteroffer() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(1, one_wood());
    let session = engine.test_open_trade_session(
        0,
        PlayerTrade {
            give: one_brick(),
            take: one_wood(),
        },
    );
    let countering_player =
        engine.open_decision_for_test(1, DecisionKind::TradeResponse { session });
    let mut counter_sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P1,
            countering_player.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Counter {
                offer: PlayerTrade {
                    give: one_wood(),
                    take: one_brick(),
                },
            })),
        ),
        &mut counter_sink,
    );
    let counter_offer_id = counter_sink
        .as_slice()
        .iter()
        .find_map(|output| match output {
            GameOutput::Event(record) => match &record.event {
                GameEvent::TradeOfferAdded { offer_id, .. } => Some(*offer_id),
                _ => None,
            },
            _ => None,
        })
        .expect("countering should add an offer");
    let other_player = engine.open_decision_for_test(2, DecisionKind::TradeResponse { session });
    let mut accept_sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P2,
            other_player.id,
            PlayerCommand::Trade(TradeCommand::Respond(TradeResponseCommand::Accept {
                offer_id: counter_offer_id,
            })),
        ),
        &mut accept_sink,
    );

    assert!(accept_sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::IllegalCommand(_),
                ..
            } if token.player_id == P2
        )
    }));
}

#[test]
fn inactive_player_cannot_open_trade_session() {
    let (mut engine, _outputs) = started_engine();
    engine.test_force_regular_action_phase(0);
    engine.test_give_resources(1, one_brick());
    let owner = engine.open_decision_for_test(1, DecisionKind::RegularCommand);
    let mut sink = Vec::new();

    apply_to_sink(
        &mut engine,
        submit(
            P1,
            owner.id,
            PlayerCommand::Trade(TradeCommand::Propose {
                offer: PlayerTrade {
                    give: one_brick(),
                    take: one_wood(),
                },
            }),
        ),
        &mut sink,
    );

    assert!(sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::IllegalCommand(_),
                ..
            } if token.player_id == P1
        )
    }));
}

#[test]
fn submit_after_game_end_is_rejected_without_mutation() {
    let (mut engine, _outputs) = started_engine();
    let decision = engine.open_decision_for_test(0, DecisionKind::RegularCommand);
    engine.test_mark_ended();
    let mut sink = Vec::new();

    let status = apply_to_sink(
        &mut engine,
        submit(
            P0,
            decision.id(),
            PlayerCommand::Regular(crate::gameplay::game::command::RegularCommand::EndMove),
        ),
        &mut sink,
    );

    assert!(matches!(status, Some(GameResult::Interrupted { .. })));
    assert!(sink.iter().any(|output| {
        matches!(
            output,
            GameOutput::CommandRejected {
                token,
                reason: CommandRejectionReason::GameEnded,
                ..
            } if token.player_id == P0
        )
    }));
}

#[test]
fn winning_knight_command_finishes_before_validating_or_moving_the_robber() {
    let mut game = SetupGameState::default().finish();
    for _ in 0..8 {
        game.players
            .get_mut(P0)
            .dev_cards_add(DevCardKind::VictoryPoint);
    }
    for _ in 0..3 {
        game.players
            .get_mut(P0)
            .dev_cards_add(DevCardKind::Usable(UsableDevCard::Knight));
    }
    game.players.get_mut(P0).dev_cards_reset_queue();
    for _ in 0..2 {
        game.players
            .get_mut(P0)
            .dev_cards_move_to_used(UsableDevCard::Knight)
            .unwrap();
    }
    let robber = game.board_state.robber_pos;
    let mut engine = GameEngine::new(game);
    let request = engine.open_decision_for_test(P0, DecisionKind::InitCommand);
    let transaction = engine
        .apply(submit(
            P0,
            request.id(),
            PlayerCommand::InitCommand(InitCommand::UseDevCard(DevCardUsage::Knight {
                rob_hex: robber,
                robbed_id: None,
            })),
        ))
        .unwrap();
    assert!(matches!(engine.result(), Some(GameResult::Win(P0))));
    assert!(!transaction.events.iter().any(|e| matches!(
        e,
        GameEvent::RobberMoved { .. } | GameEvent::ResourceStolen { .. }
    )));
    assert_eq!(engine.table().board_state.robber_pos, robber);
}

#[test]
fn unavailable_knight_cannot_mutate_largest_army_or_player_inventory() {
    let mut game = SetupGameState::default().finish();
    for _ in 0..2 {
        game.players
            .get_mut(P0)
            .dev_cards_add(DevCardKind::Usable(UsableDevCard::Knight));
    }
    game.players.get_mut(P0).dev_cards_reset_queue();
    for _ in 0..2 {
        game.players
            .get_mut(P0)
            .dev_cards_move_to_used(UsableDevCard::Knight)
            .unwrap();
    }
    let before = serde_json::to_value(&game.players).unwrap();
    assert!(
        game.players
            .get_mut(P0)
            .dev_cards_move_to_used(UsableDevCard::Knight)
            .is_err()
    );
    assert_eq!(serde_json::to_value(&game.players).unwrap(), before);
}

#[test]
fn initial_placement_with_disconnected_road_leaves_board_intact() {
    let mut init = SetupGameState::default();
    let road = Road {
        path: init.board.paths()[0],
    };
    let settlement = init
        .board
        .arrangement
        .intersections()
        .into_iter()
        .find(|v| !road.path.intersections().contains(v))
        .unwrap();
    let before = serde_json::to_value(&init.builds).unwrap();
    assert!(
        init.builds
            .try_init_place(
                P0,
                road,
                crate::gameplay::primitives::Establishment {
                    vtx: settlement,
                    stage: crate::gameplay::primitives::EstablishmentType::Settlement
                }
            )
            .is_err()
    );
    assert_eq!(serde_json::to_value(&init.builds).unwrap(), before);
}

#[test]
fn road_building_rejects_voluntary_one_road_and_skip_when_two_are_legal() {
    use crate::gameplay::{
        field::state::BuildCollection,
        primitives::{BoardBuildData, Establishment, EstablishmentType},
    };
    for skip in [false, true] {
        let mut game = SetupGameState::default().finish();
        let seed = game.board.paths()[0];
        let path = seed.intersections()[0]
            .paths_arr()
            .into_iter()
            .find(|p| *p != seed && game.board.paths().contains(p))
            .unwrap();
        let mut builds = (0..4)
            .map(|_| BuildCollection::default())
            .collect::<Vec<_>>();
        builds[0].roads.push(Road { path: seed });
        builds[0].establishments.push(Establishment {
            vtx: seed.intersections()[0],
            stage: EstablishmentType::Settlement,
        });
        game.builds = BoardBuildData::from_build_collections(builds);
        assert_eq!(
            crate::gameplay::game::legal::required_road_building_count(
                &game.builds,
                P0,
                game.board.paths()
            ),
            2
        );
        let mut engine = GameEngine::new(game);
        give_active_dev_card(&mut engine, P0, UsableDevCard::RoadBuild);
        let request = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
        let before = serde_json::to_value(engine.table()).unwrap();
        let usage = if skip {
            DevCardUsage::RoadBuildSkip
        } else {
            DevCardUsage::RoadBuildOne(path)
        };
        let result = engine
            .apply(submit(
                P0,
                request.id(),
                PlayerCommand::Regular(RegularCommand::UseDevCard(usage)),
            ))
            .unwrap();
        assert!(
            result
                .events
                .iter()
                .any(|e| matches!(e, GameEvent::CommandRejected { .. }))
        );
        assert_eq!(serde_json::to_value(engine.table()).unwrap(), before);
    }
}

#[test]
fn initial_road_requires_the_recorded_initial_settlement_and_survives_snapshot() {
    let mut engine = GameEngine::from_init(SetupGameState::default(), RunOptions::default());
    engine.apply_event(&GameEvent::GameStarted).unwrap();
    let road = Road {
        path: engine.table().board.paths()[0],
    };
    let settlement = road.path.intersections()[0];
    engine
        .apply_event(&GameEvent::InitialSettlementBuilt {
            player_id: P0,
            settlement,
        })
        .unwrap();
    let mut restored = GameEngine::from_snapshot(
        engine.snapshot(),
        engine.table().board.clone(),
        RunOptions::default(),
    )
    .unwrap();
    restored
        .apply_event(&GameEvent::InitialRoadBuilt {
            player_id: P0,
            road,
        })
        .unwrap();
    assert_eq!(restored.table().builds.by_player(P0).settlements_count(), 1);
    assert_eq!(restored.table().builds.by_player(P0).roads_count(), 1);
    assert!(
        restored
            .apply_event(&GameEvent::InitialRoadBuilt {
                player_id: P0,
                road
            })
            .is_err()
    );
}

#[test]
fn split_setup_commands_replay_and_rebuild_index_at_every_boundary() {
    let mut engine = GameEngine::from_init(SetupGameState::default(), RunOptions::default());
    let initial = engine.snapshot();
    let board = engine.table().board.clone();
    let mut journal = engine.start().unwrap().events.to_vec();
    let mut actors = Vec::new();
    for _ in 0..8 {
        let request = engine.pending_decisions().next().unwrap().clone();
        assert_eq!(request.kind, DecisionKind::InitialSettlement);
        actors.push(request.player_id.get());
        let placement = engine.legal_initial_placements(request.player_id)[0];
        let transaction = engine
            .apply(submit(
                request.player_id,
                request.id,
                PlayerCommand::InitialSettlement(placement.settlement_pos()),
            ))
            .unwrap();
        assert!(!transaction.events.iter().any(|e| matches!(
            e,
            GameEvent::InitialRoadBuilt { .. } | GameEvent::CommandRejected { .. }
        )));
        journal.extend(transaction.events.iter().cloned());
        let restored =
            GameEngine::from_snapshot(engine.snapshot(), board.clone(), RunOptions::default())
                .unwrap();
        assert_eq!(engine.index(), restored.index());
        // Resume from the serialized state between the two decisions.
        let snapshot =
            serde_json::from_value(serde_json::to_value(engine.snapshot()).unwrap()).unwrap();
        engine = GameEngine::from_snapshot(snapshot, board.clone(), RunOptions::default()).unwrap();
        let road_request = engine.pending_decisions().next().unwrap().clone();
        assert!(
            matches!(road_request.kind,DecisionKind::InitialRoad{settlement} if settlement==placement.settlement_pos())
        );
        let before = serde_json::to_value(engine.table()).unwrap();
        let invalid = engine
            .table()
            .board
            .paths()
            .iter()
            .copied()
            .find(|p| !p.intersections().contains(&placement.settlement_pos()))
            .unwrap();
        let rejected = engine
            .apply(submit(
                road_request.player_id,
                road_request.id,
                PlayerCommand::InitialRoad(invalid),
            ))
            .unwrap();
        assert!(
            rejected
                .events
                .iter()
                .any(|e| matches!(e, GameEvent::CommandRejected { .. }))
        );
        assert_eq!(serde_json::to_value(engine.table()).unwrap(), before);
        journal.extend(rejected.events.iter().cloned());
        let transaction = engine
            .apply(submit(
                road_request.player_id,
                road_request.id,
                PlayerCommand::InitialRoad(placement.road_pos()),
            ))
            .unwrap();
        assert!(
            !transaction
                .events
                .iter()
                .any(|e| matches!(e, GameEvent::CommandRejected { .. }))
        );
        journal.extend(transaction.events.iter().cloned());
    }
    assert_eq!(actors, vec![0, 1, 2, 3, 3, 2, 1, 0]);
    assert!(matches!(
        engine.pending_decisions().next().unwrap().kind,
        DecisionKind::InitCommand
    ));
    let mut replay =
        GameEngine::from_snapshot(initial, board.clone(), RunOptions::default()).unwrap();
    for event in journal {
        replay.apply_event(&event).unwrap();
        let restored =
            GameEngine::from_snapshot(replay.snapshot(), board.clone(), RunOptions::default())
                .unwrap();
        assert_eq!(replay.index(), restored.index());
    }
    assert_eq!(
        serde_json::to_value(replay.snapshot()).unwrap(),
        serde_json::to_value(engine.snapshot()).unwrap()
    );
}

#[test]
fn road_building_uses_all_remaining_pieces_or_zero_when_none() {
    use crate::gameplay::{field::state::BuildCollection, primitives::BoardBuildData};
    for pieces_used in [14, 15] {
        let mut game = SetupGameState::default().finish();
        let mut builds = (0..4)
            .map(|_| BuildCollection::default())
            .collect::<Vec<_>>();
        builds[0].roads = game.board.paths()[..pieces_used]
            .iter()
            .map(|&path| Road { path })
            .collect();
        game.builds = BoardBuildData::from_build_collections(builds);
        let required = crate::gameplay::game::legal::required_road_building_count(
            &game.builds,
            P0,
            game.board.paths(),
        );
        assert_eq!(required, 15 - pieces_used);
        let usage = if required == 0 {
            DevCardUsage::RoadBuildSkip
        } else {
            let path = crate::gameplay::game::legal::legal_k_road_extensions::<1>(
                &game.builds,
                P0,
                game.board.paths(),
            )
            .next()
            .unwrap()[0];
            DevCardUsage::RoadBuildOne(path)
        };
        let mut engine = GameEngine::new(game);
        give_active_dev_card(&mut engine, P0, UsableDevCard::RoadBuild);
        let request = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
        let transaction = engine
            .apply(submit(
                P0,
                request.id(),
                PlayerCommand::Regular(RegularCommand::UseDevCard(usage)),
            ))
            .unwrap();
        assert!(
            !transaction
                .events
                .iter()
                .any(|e| matches!(e, GameEvent::CommandRejected { .. }))
        );
        assert_eq!(engine.table().builds.by_player(P0).roads_count(), 15);
        let restored = GameEngine::from_snapshot(
            engine.snapshot(),
            engine.table().board.clone(),
            RunOptions::default(),
        )
        .unwrap();
        assert_eq!(engine.index(), restored.index());
    }
}

#[test]
fn single_yop_matches_upstream_shortage_options_and_is_replayable() {
    use crate::gameplay::game::legal::single_yop_allowed;
    for wood in 0..=2 {
        for brick in 0..=2 {
            for sheep in 0..=2 {
                for wheat in 0..=2 {
                    for ore in 0..=2 {
                        let bank = ResourceSet {
                            wood,
                            brick,
                            sheep,
                            wheat,
                            ore,
                        };
                        for r in Resource::iter() {
                            // Independent enumeration of upstream's failed unordered pairs.
                            let mut allowed = false;
                            for i in 0..5 {
                                for j in i..5 {
                                    let a = Resource::ALL[i];
                                    let b = Resource::ALL[j];
                                    let mut pair = ResourceSet::EMPTY;
                                    pair[a] += 1;
                                    pair[b] += 1;
                                    if !Resource::iter().all(|r| bank[r] >= pair[r])
                                        && (r == a || r == b)
                                        && bank[r] > 0
                                    {
                                        allowed = true;
                                    }
                                }
                            }
                            assert_eq!(single_yop_allowed(&bank, r), allowed);
                        }
                    }
                }
            }
        }
    }
    let mut engine = GameEngine::new(SetupGameState::default().finish());
    // One bank resource shortage exposes one-resource choices upstream.
    engine.test_give_resources(
        P1,
        ResourceSet {
            brick: 19,
            ..ResourceSet::EMPTY
        },
    );
    give_active_dev_card(&mut engine, P0, UsableDevCard::YearOfPlenty);
    let request = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
    let initial = engine.snapshot();
    let transaction = engine
        .apply(submit(
            P0,
            request.id(),
            PlayerCommand::Regular(RegularCommand::UseDevCard(DevCardUsage::YearOfPlentyOne(
                Resource::Wood,
            ))),
        ))
        .unwrap();
    assert!(
        !transaction
            .events
            .iter()
            .any(|e| matches!(e, GameEvent::CommandRejected { .. }))
    );
    assert_eq!(engine.table().players.get(P0).resources().wood, 1);
    assert_eq!(engine.table().bank.resources.wood, 18);
    let mut replay =
        GameEngine::from_snapshot(initial, engine.table().board.clone(), RunOptions::default())
            .unwrap();
    for event in transaction.events {
        replay.apply_event(&event).unwrap();
    }
    assert_eq!(
        serde_json::to_value(replay.snapshot()).unwrap(),
        serde_json::to_value(engine.snapshot()).unwrap()
    );
    let restored = GameEngine::from_snapshot(
        engine.snapshot(),
        engine.table().board.clone(),
        RunOptions::default(),
    )
    .unwrap();
    assert_eq!(engine.index(), restored.index());
}

#[test]
fn road_building_can_finish_the_game_after_the_first_road() {
    use crate::gameplay::{
        field::state::BuildCollection,
        primitives::{BoardBuildData, Establishment, EstablishmentType},
    };
    let mut game = SetupGameState::default().finish();
    let mut builds = (0..4)
        .map(|_| BuildCollection::default())
        .collect::<Vec<_>>();
    let mut settlements = Vec::new();
    for &vtx in game.board.intersections() {
        if settlements
            .iter()
            .all(|other: &crate::topology::Intersection| !other.neighbors().contains(&vtx))
        {
            settlements.push(vtx);
            if settlements.len() == 3 {
                break;
            }
        }
    }
    let seed = settlements[0]
        .paths_arr()
        .into_iter()
        .find(|p| game.board.paths().contains(p))
        .unwrap();
    builds[0].roads.push(Road { path: seed });
    builds[0].establishments = settlements
        .into_iter()
        .map(|vtx| Establishment {
            vtx,
            stage: EstablishmentType::Settlement,
        })
        .collect();
    game.builds = BoardBuildData::from_build_collections(builds);
    let plan = crate::gameplay::game::legal::legal_k_road_extensions::<4>(
        &game.builds,
        P0,
        game.board.paths(),
    )
    .find(|plan| {
        let mut candidate = game.clone();
        for path in plan {
            candidate
                .builds
                .try_build(P0, Build::Road(Road { path: *path }))
                .unwrap();
        }
        crate::gameplay::game::index::GameIndex::rebuild(&candidate).longest_road_lengths[0] == 5
    })
    .unwrap();
    for path in &plan[..3] {
        game.builds
            .try_build(P0, Build::Road(Road { path: *path }))
            .unwrap();
    }
    for _ in 0..5 {
        game.players
            .get_mut(P0)
            .dev_cards_add(DevCardKind::VictoryPoint);
    }
    let mut engine = GameEngine::new(game);
    give_active_dev_card(&mut engine, P0, UsableDevCard::RoadBuild);
    assert_eq!(
        crate::gameplay::game::legal::required_road_building_count(
            &engine.table().builds,
            P0,
            engine.table().board.paths()
        ),
        2
    );
    let request = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
    let transaction = engine
        .apply(submit(
            P0,
            request.id(),
            PlayerCommand::Regular(RegularCommand::UseDevCard(DevCardUsage::RoadBuildOne(
                plan[3],
            ))),
        ))
        .unwrap();
    assert!(matches!(engine.result(), Some(GameResult::Win(P0))));
    assert_eq!(
        transaction
            .events
            .iter()
            .filter(|e| matches!(e, GameEvent::FreeRoadBuilt { .. }))
            .count(),
        1
    );
    assert!(
        !transaction
            .events
            .iter()
            .any(|e| matches!(e, GameEvent::CommandRejected { .. }))
    );
}

#[test]
fn road_building_zero_roads_when_the_network_has_no_legal_extension() {
    let mut engine = GameEngine::new(SetupGameState::default().finish());
    give_active_dev_card(&mut engine, P0, UsableDevCard::RoadBuild);
    let request = engine.open_decision_for_test(P0, DecisionKind::RegularCommand);
    let transaction = engine
        .apply(submit(
            P0,
            request.id(),
            PlayerCommand::Regular(RegularCommand::UseDevCard(DevCardUsage::RoadBuildSkip)),
        ))
        .unwrap();
    assert!(!transaction.events.iter().any(|e| matches!(
        e,
        GameEvent::CommandRejected { .. } | GameEvent::FreeRoadBuilt { .. }
    )));
    assert!(engine.dev_card_used_this_turn());
}
