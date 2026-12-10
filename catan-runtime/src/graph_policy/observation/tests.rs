use catan_core::{
    dice_roll,
    gameplay::{
        game::{
            decision::{DecisionId, DecisionKind, DecisionLifetime, OpenDecision},
            engine::GameEngine,
            event::GameEvent,
            run::RunOptions,
            state::SetupGameState,
        },
        primitives::{
            player::PlayerId,
            resource::{Resource, ResourceSet},
        },
        random::{FixedDice, GameRandomBuilder},
    },
};
use rand::{SeedableRng, rngs::SmallRng};
use serde_json::json;

use crate::graph_policy::{
    decision::{Action, GraphSession, tests::robber_fixture_with_hands},
    session::{GameSession, SessionConfig},
};

#[test]
fn exports_real_policy_frames() {
    let setup = GraphSession::new(SessionConfig {
        domestic_trade_enabled: false,
        ..SessionConfig::default()
    })
    .unwrap();
    let spec = setup.spec().unwrap();
    let setup_frame = setup.frame().unwrap();
    assert_eq!(setup_frame.observation.global[0], 1.0);
    assert_eq!(setup_frame.observation.global[16], 0.0);
    assert_eq!(
        setup_frame
            .observation
            .hexes
            .iter()
            .filter(|row| row[5] == 1.0)
            .count(),
        1
    );
    assert_eq!(
        setup_frame
            .observation
            .hexes
            .iter()
            .filter(|row| row[16] == 1.0)
            .count(),
        1
    );
    for level in setup_frame.observation.global[72..96].chunks_exact(4) {
        assert_eq!(level, &[0.0, 0.0, 0.0, 1.0]);
    }

    let brick = ResourceSet {
        brick: 2,
        ..ResourceSet::EMPTY
    };
    let ore = ResourceSet {
        ore: 2,
        ..ResourceSet::EMPTY
    };
    let (robber, target) = robber_fixture_with_hands(&[brick, ore]);
    let (swapped, _) = robber_fixture_with_hands(&[ore, brick]);
    let robber = GraphSession::from_native(robber).unwrap();
    let swapped = GraphSession::from_native(swapped).unwrap();
    let target_id = robber.topology().tile_id(target).unwrap();
    let robber = robber.frame().unwrap();
    let swapped = swapped.frame().unwrap();
    assert_eq!(robber.kind, DecisionKind::MoveRobber);
    assert_eq!(robber.observation.global[6], 1.0);
    assert_eq!(robber.observation.global[40], 2.0);
    assert_eq!(robber.observation.global[48], 2.0);
    assert_eq!(robber.observation, swapped.observation);
    assert_eq!(robber.mask, swapped.mask);
    for victim in [1, 2] {
        let id = Action::Robber {
            hex: target_id as u8,
            victim: Some(PlayerId::new(victim)),
        }
        .encode()
        .unwrap();
        assert!(robber.mask[id as usize]);
    }

    let mut payload = serde_json::to_value(spec).unwrap();
    payload["frames"] =
        json!({ "setup": setup_frame, "robber": robber, "robber_swapped": swapped });
    payload["robber_hex"] = json!(target_id);
    println!("GRAPH_POLICY_FIXTURE={payload}");
}

#[test]
fn canonical_indices_and_setup_road_share_the_action_topology() {
    let mut setup = GraphSession::new(SessionConfig {
        domestic_trade_enabled: false,
        ..SessionConfig::default()
    })
    .unwrap();
    let spec = setup.spec().unwrap();
    for (hex_id, (nodes, edges)) in spec
        .topology
        .hex_nodes
        .iter()
        .zip(&spec.topology.hex_edges)
        .enumerate()
    {
        assert!(nodes.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(edges.windows(2).all(|pair| pair[0] < pair[1]));
        let hex = setup.topology().tile(hex_id).unwrap();
        for node in hex.vertices_arr() {
            assert!(nodes.contains(&(setup.topology().node_id(node).unwrap() as i32)));
        }
        for path in hex.paths_arr() {
            let id = setup.topology().edge_id(path).unwrap();
            assert!(edges.contains(&(id as i32)));
            let [left, right] = spec.topology.edge_nodes[id];
            assert!(left < right && nodes.contains(&left) && nodes.contains(&right));
        }
    }
    let frame = setup.frame().unwrap();
    let action = frame.mask.iter().position(|&legal| legal).unwrap() as u32;
    let Action::Settlement(node) = Action::decode(action).unwrap() else {
        panic!("expected settlement")
    };
    let step = setup.step(frame.key, action).unwrap();
    let road_frame = step.next_frame.unwrap();
    assert_eq!(road_frame.observation.global[1], 1.0);
    assert_eq!(road_frame.observation.nodes[node as usize][12], 1.0);
    assert_eq!(road_frame.observation.nodes[node as usize][4], 1.0);
    assert_eq!(road_frame.observation.nodes[node as usize][0], 1.0);
    for (id, _) in road_frame
        .mask
        .iter()
        .enumerate()
        .filter(|(_, allowed)| **allowed)
    {
        let Action::Road(edge) = Action::decode(id as u32).unwrap() else {
            panic!("expected road")
        };
        assert!(spec.topology.edge_nodes[edge as usize].contains(&i32::from(node)));
    }
}

#[test]
fn discard_observes_the_request_actor_and_the_current_draft() {
    let p1 = PlayerId::new(1);
    let mut state = SetupGameState::default().finish();
    state
        .transfer_from_bank(
            ResourceSet {
                wood: 9,
                ..ResourceSet::EMPTY
            },
            p1,
        )
        .unwrap();
    let mut engine = GameEngine::new_with_options(
        state,
        RunOptions {
            domestic_trade_enabled: Some(false),
            random: GameRandomBuilder::from_rng(SmallRng::seed_from_u64(0))
                .dice(FixedDice::new(dice_roll!(7)))
                .build(),
            ..RunOptions::default()
        },
    );
    engine
        .apply_event(&GameEvent::DecisionOpened(OpenDecision {
            id: DecisionId(0),
            player_id: PlayerId::new(0),
            kind: DecisionKind::InitCommand,
            lifetime: DecisionLifetime::OneShot,
        }))
        .unwrap();
    let native = GameSession::from_engine(
        SessionConfig {
            domestic_trade_enabled: false,
            ..SessionConfig::default()
        },
        engine,
    )
    .unwrap();
    let mut game = GraphSession::from_native(native).unwrap();
    let roll_key = game.frame().unwrap().key;
    game.step(roll_key, Action::RollDice.encode().unwrap())
        .unwrap();
    let frame = game.frame().unwrap();
    assert_eq!(frame.key.actor, PlayerId::new(1));
    assert_eq!(
        &frame.observation.global[7..16],
        &[1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]
    );
    assert_eq!(frame.observation.global[18], 9.0);
    assert_eq!(
        &frame.observation.global[96..],
        &[4.0, 4.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    );
    let action = Action::Discard(Resource::Wood).encode().unwrap();
    let key = frame.key;
    let step = game.step(key, action).unwrap();
    let next = step.next_frame.unwrap();
    assert_eq!(step.native_commands, 0);
    assert_eq!(next.key.decision_seq, key.decision_seq + 1);
    assert_eq!(next.observation.global[18], 9.0);
    assert_eq!(
        &next.observation.global[96..],
        &[4.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0]
    );
}
