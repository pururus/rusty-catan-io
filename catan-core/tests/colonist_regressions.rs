use catan_core::{
    GameEngine, RunOptions,
    gameplay::game::{engine::GameEngineSnapshot, event::GameEvent, query::GameQuery},
};
use serde_json::{Value, json};

fn replay(raw: &str) {
    let fixture: Value = serde_json::from_str(raw).unwrap();
    let initial: GameEngineSnapshot = serde_json::from_value(fixture["initial"].clone()).unwrap();
    let board = initial.state.table().board.clone();
    let mut engine =
        GameEngine::from_snapshot(initial, board.clone(), RunOptions::default()).unwrap();
    for (seq, event) in fixture["events"].as_array().unwrap().iter().enumerate() {
        let event: GameEvent = serde_json::from_value(event.clone()).unwrap();
        engine
            .apply_event(&event)
            .unwrap_or_else(|e| panic!("{} event {seq}: {e:?}", fixture["colonist_game_id"]));
        // Award history must survive reconstruction at every event boundary,
        // including a tie created by cutting an opponent's road.
        let restored =
            GameEngine::from_snapshot(engine.snapshot(), board.clone(), RunOptions::default())
                .unwrap();
        assert_eq!(
            engine.index(),
            restored.index(),
            "{} event {seq}",
            fixture["colonist_game_id"]
        );
    }
    let table = engine.table();
    let expected = &fixture["expected"];
    assert_eq!(json!(table.bank.resources), expected["bank"]);
    let resources: Vec<_> = (0..4).map(|p| *table.players.get(p).resources()).collect();
    assert_eq!(json!(resources), expected["resources"]);
    assert_eq!(
        json!(engine.index().longest_road_lengths),
        expected["roads"]
    );
    assert_eq!(
        json!(engine.index().longest_road_owner),
        expected["road_owner"]
    );
    assert_eq!(
        json!(engine.index().largest_army_owner),
        expected["army_owner"]
    );
    if let Some(winner) = fixture["winner"].as_u64() {
        assert_eq!(
            GameQuery::new(table, engine.index()).check_win_condition((winner as u8).into()),
            Some((winner as u8).into())
        );
    }
}

#[test]
fn monopoly_preserves_road_award_and_snapshot_owner() {
    replay(include_str!("fixtures/colonist-154974166.json"));
}
#[test]
fn blocked_loop_counts_both_terminal_road_ends() {
    replay(include_str!("fixtures/colonist-190636189.json"));
}
#[test]
fn winning_knight_finishes_without_inventing_a_robber_move() {
    replay(include_str!("fixtures/colonist-191918444.json"));
}
#[test]
fn road_building_may_stop_after_one_road() {
    replay(include_str!("fixtures/colonist-189516933.json"));
}

#[test]
fn off_turn_points_do_not_choose_the_wrong_winner() {
    replay(include_str!("fixtures/colonist-189800944.json"));
}
#[test]
fn interrupted_setup_preserves_the_unpaired_settlement() {
    replay(include_str!("fixtures/colonist-173673964.json"));
}
