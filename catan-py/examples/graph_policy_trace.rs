//! Replay Python-selected action IDs directly against the Rust adapter.

use std::io;

use catan_runtime::graph_policy::{
    decision::GraphSession,
    session::{EpisodeOutcome, SessionConfig},
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Replay {
    seed: u64,
    max_turns: Option<u64>,
    actions: Vec<u32>,
}

fn main() -> Result<(), String> {
    let replay: Replay = serde_json::from_reader(io::stdin().lock()).map_err(message)?;
    let mut game = GraphSession::new(SessionConfig {
        seed: replay.seed,
        max_turns: replay.max_turns,
        domestic_trade_enabled: false,
        ..SessionConfig::default()
    })
    .map_err(message)?;
    let initial = serde_json::to_value(game.frame()).map_err(message)?;
    let mut steps = Vec::with_capacity(replay.actions.len());
    for action_id in replay.actions {
        let key = game.frame().ok_or("action after the game ended")?.key;
        let step = game.step(key, action_id).map_err(message)?;
        steps.push(json!({
            "key": step.acted_key,
            "action_id": step.action_id,
            "events": step.events,
            "native_commands": step.native_commands,
            "rewards": step.rewards,
            "outcome": step.outcome.map(outcome),
            "next_frame": step.next_frame,
        }));
    }
    println!("{}", json!({"initial": initial, "steps": steps}));
    Ok(())
}

fn message(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}

fn outcome(outcome: EpisodeOutcome) -> Value {
    match outcome {
        EpisodeOutcome::Win(winner) => json!({"kind": "win", "winner": winner.get()}),
        EpisodeOutcome::LimitReached { turns } => json!({"kind": "limit", "turns": turns}),
    }
}
