//! Differential replay of omniscient Colonist records against the v0.1 engine.
use catan_core::{
    algorithm,
    gameplay::{
        field::{BoardArrangement, PortMap, PortPos, state::FieldBuildParam},
        game::{
            engine::GameEngine,
            event::{EventVisibility, GameEvent},
            query::GameQuery,
            run::RunOptions,
            state::SetupGameState,
        },
        primitives::{
            PortKind, Resource, ResourceSet, Tile,
            dev_card::{DevCardKind, UsableDevCard},
            player::PlayerId,
        },
    },
    math::dice::TileNum,
    topology::{Hex, HexIndex, SignedAxis},
};
use catan_runtime::snapshot::SnapshotStore;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, Write},
    path::PathBuf,
};

fn num(v: &Value) -> i32 {
    v.as_i64().unwrap() as i32
}
fn resource(n: i32) -> Resource {
    match n {
        1 => Resource::Wood,
        2 => Resource::Brick,
        3 => Resource::Sheep,
        4 => Resource::Wheat,
        5 => Resource::Ore,
        _ => panic!("unknown resource {n}"),
    }
}
fn dev(n: i32) -> DevCardKind {
    match n {
        11 => DevCardKind::Usable(UsableDevCard::Knight),
        12 => DevCardKind::VictoryPoint,
        13 => DevCardKind::Usable(UsableDevCard::Monopoly),
        14 => DevCardKind::Usable(UsableDevCard::RoadBuild),
        15 => DevCardKind::Usable(UsableDevCard::YearOfPlenty),
        _ => panic!("unknown dev {n}"),
    }
}
fn pid(i: usize) -> PlayerId {
    PlayerId::try_from(i).unwrap()
}
fn board(input: &Value) -> BoardArrangement {
    let coord = |x: i32, y: i32| {
        if input["canonical_layout"].as_bool().unwrap_or(false) {
            Hex::new(-y, x + y)
        } else {
            Hex::new(x, y)
        }
    };
    let mut tiles = vec![Tile::Desert; 19];
    for t in input["map"]["tileHexStates"].as_object().unwrap().values() {
        let h = coord(num(&t["x"]), num(&t["y"]));
        let tile = if num(&t["type"]) == 0 {
            Tile::Desert
        } else {
            Tile::Resource {
                resource: resource(num(&t["type"])),
                number: TileNum::new(num(&t["diceNumber"]) as u8).unwrap(),
            }
        };
        tiles[h.index().to_spiral()] = tile;
    }
    let mut ports = PortMap::new();
    for p in input["map"]["portEdgeStates"].as_object().unwrap().values() {
        // Colonist's edge is represented by its two adjacent hexes. Orient the
        // port from the ocean hex towards the land for the engine's PortPos.
        let h = coord(num(&p["x"]), num(&p["y"]));
        let delta = match num(&p["z"]) {
            0 => coord(0, -1),
            1 => coord(-1, 0),
            2 => coord(-1, 1),
            _ => unreachable!(),
        };
        let other = h + delta;
        let (land, ocean) = if h.norm() <= 2 {
            (h, other)
        } else {
            (other, h)
        };
        let orient = (0..6)
            .map(SignedAxis::from_dir)
            .find(|d| ocean + d.dir() == land)
            .unwrap();
        let kind = if num(&p["type"]) == 1 {
            PortKind::Universal
        } else {
            PortKind::Special(resource(num(&p["type"]) - 1))
        };
        ports.insert(PortPos { hex: ocean, orient }, kind);
    }
    assert_eq!(tiles.len(), HexIndex::spiral_start_of_ring(3));
    BoardArrangement::try_build(2, tiles.into_iter().collect(), ports).unwrap()
}
// Independent audit oracle, not a patch to the engine: aggregate demand before
// distributing. If multiple players cannot all be paid, that resource stays
// in the bank. A sole claimant can receive the remaining cards.
fn aggregate_distribution(engine: &GameEngine, roll: u8) -> [ResourceSet; 4] {
    let state = engine.table();
    let mut claims = [ResourceSet::EMPTY; 4];
    for (p, claim) in claims.iter_mut().enumerate() {
        for build in &state.builds.by_player(pid(p)).establishments {
            for hex in build.vtx.as_arr() {
                if hex.norm() > 2 || hex == state.board_state.robber_pos {
                    continue;
                }
                if let Tile::Resource { resource, number } = state.board.arrangement[hex] {
                    if number == TileNum::new(roll).unwrap() {
                        claim[resource] += u16::from(build.stage.harvest_amount());
                    }
                }
            }
        }
    }
    for resource in Resource::iter() {
        let total: u16 = claims.iter().map(|r| u16::from(r[resource])).sum();
        if total > u16::from(state.bank.resources[resource]) {
            let recipients = claims.iter().filter(|r| r[resource] > 0).count();
            for r in &mut claims {
                r[resource] = if recipients == 1 {
                    r[resource].min(state.bank.resources[resource])
                } else {
                    0
                };
            }
        }
    }
    claims
}
fn fail(kind: &str, idx: usize, detail: Value) -> Value {
    json!({"kind":kind,"source_index":idx,"detail":detail})
}
fn run(input: &Value) -> Result<Value, String> {
    let mut init = SetupGameState::new(FieldBuildParam {
        n_players: 4,
        arrangement: board(input),
    });
    init.bank.dev_cards =
        serde_json::from_value(input["deck"].clone()).map_err(|e| e.to_string())?;
    let mut engine = GameEngine::from_init(init, RunOptions::default());
    let export = input["export_dir"].as_str().map(PathBuf::from);
    let mut journal = None;
    if let Some(dir) = &export {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        SnapshotStore::new_in(dir.join("checkpoints"))
            .map_err(|e| e.to_string())?
            .write_checkpoint_at(&engine, 0)
            .map_err(|e| format!("checkpoint: {e}"))?;
        journal = Some(fs::File::create(dir.join("journal.jsonl")).map_err(|e| e.to_string())?);
    }
    let mut seq = 0;
    let mut apply = |engine: &mut GameEngine,
                     event: &GameEvent,
                     source: usize|
     -> Result<(), String> {
        engine.apply_event(event).map_err(|e| format!("{e:?}"))?;
        seq += 1;
        if let Some(file) = &mut journal {
            writeln!(file,"{}",json!({"schema":"rusty-catan.journal.v1","seq":seq,"event":event,"visibility":EventVisibility::for_event(event),"colonist_source_index":source})).map_err(|e|e.to_string())?;
        }
        Ok(())
    };
    apply(&mut engine, &GameEvent::GameStarted, 0)?;
    let mut issues = Vec::new();
    let mut checks = 0;
    let mut applied = 1;
    let mut seen = std::collections::BTreeSet::new();
    let mut stopped = false;
    for step in input["steps"].as_array().unwrap() {
        let idx = step["source_index"].as_u64().unwrap() as usize;
        for raw in step["events"].as_array().unwrap() {
            let event: GameEvent = serde_json::from_value(raw.clone())
                .map_err(|e| format!("event at {idx}: {e}: {raw}"))?;
            if let GameEvent::ResourcesDistributed { by_player } = &event {
                let roll = step["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|e| e["DiceRolled"]["value"].as_u64());
                if let Some(roll) = roll {
                    let player = step["events"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find_map(|e| e["DiceRolled"]["player_id"].as_u64())
                        .unwrap();
                    let predicted = algorithm::resource_distribution_for_roll(
                        engine.state(),
                        pid(player as usize),
                        TileNum::new(roll as u8).unwrap(),
                    );
                    let mut a = [ResourceSet::EMPTY; 4];
                    let mut b = a;
                    for (p, r) in &predicted {
                        a[p.index()] += *r;
                    }
                    for (p, r) in by_player {
                        b[p.index()] += *r;
                    }
                    let reference = aggregate_distribution(&engine, roll as u8);
                    if reference != b {
                        issues.push(fail(
                            "aggregate_harvest",
                            idx,
                            json!({"reference":reference,"colonist":b}),
                        ));
                    }
                    if a != b {
                        issues.push(fail("harvest",idx,json!({"roll":roll,"bank":engine.table().bank.resources,"engine":a,"colonist":b,"aggregate_policy_matches":reference==b})));
                        if !input["continue_harvest"].as_bool().unwrap_or(false) {
                            stopped = true;
                            break;
                        }
                    }
                }
            }
            if let Err(e) = apply(&mut engine, &event, idx) {
                issues.push(fail("apply", idx, json!({"error":e,"event":raw})));
                stopped = true;
                break;
            }
            applied += 1;
        }
        if stopped {
            break;
        }
        let expected = &step["expected"];
        if expected.is_null() {
            continue;
        }
        checks += 1;
        let table = engine.table();
        let hands: Vec<_> = (0..4)
            .map(|p| *table.players.get(pid(p)).resources())
            .collect();
        let bank = serde_json::to_value(table.bank.resources).unwrap();
        let hv = serde_json::to_value(&hands).unwrap();
        if hv != expected["resources"] || bank != expected["bank"] {
            issues.push(fail("resources",idx,json!({"engine_hands":hv,"colonist_hands":expected["resources"],"engine_bank":bank,"colonist_bank":expected["bank"]})));
            stopped = true;
            break;
        }
        let q = GameQuery::new(table, engine.index());
        let roads: Vec<_> = (0..4).map(|p| q.count_max_tract_length(pid(p))).collect();
        let owner = q.longest_road_owner().map(|p| p.index());
        for (kind, a, b) in [
            (
                "longest_road_length",
                json!(roads),
                expected["roads"].clone(),
            ),
            (
                "longest_road_owner",
                json!(owner),
                expected["road_owner"].clone(),
            ),
            (
                "largest_army_owner",
                json!(q.largest_army_owner().map(|p| p.index())),
                expected["army_owner"].clone(),
            ),
        ] {
            if a != b && seen.insert(kind) {
                issues.push(fail(kind, idx, json!({"engine":a,"colonist":b})));
            }
        }
        let ratios: Vec<_> = (0..4)
            .map(|p| {
                let mut r = ResourceSet {
                    brick: 4,
                    wood: 4,
                    wheat: 4,
                    sheep: 4,
                    ore: 4,
                };
                for port in &engine.index().ports_acquired[p] {
                    match port {
                        PortKind::Universal => {
                            for resource in Resource::iter() {
                                r[resource] = r[resource].min(3)
                            }
                        }
                        PortKind::Special(resource) => r[*resource] = 2,
                    }
                }
                r
            })
            .collect();
        if json!(ratios) != expected["ratios"] && seen.insert("port_ratios") {
            issues.push(fail(
                "port_ratios",
                idx,
                json!({"engine":ratios,"colonist":expected["ratios"]}),
            ));
        }
        let builds: Vec<_> = (0..4)
            .map(|p| {
                let b = table.builds.by_player(pid(p));
                [b.settlements_count(), b.cities_count(), b.roads_count()]
            })
            .collect();
        let bv = json!(builds);
        if bv != expected["builds"] {
            issues.push(fail(
                "builds",
                idx,
                json!({"engine":bv,"colonist":expected["builds"]}),
            ));
            stopped = true;
            break;
        }
        for p in 0..4 {
            let data = table.players.get(pid(p)).dev_cards();
            let mut cards = catan_core::gameplay::primitives::dev_card::DevCardSet::ZERO;
            for c in expected["dev"][p].as_array().unwrap() {
                cards[dev(num(c))] += 1;
            }
            let mut used = catan_core::gameplay::primitives::dev_card::DevCardSet::ZERO;
            for c in expected["used"][p].as_array().unwrap() {
                used[dev(num(c))] += 1;
            }
            if used.usable != data.used {
                issues.push(fail(
                    "dev_cards_used",
                    idx,
                    json!({"player":p,"engine":data.used,"colonist":used}),
                ));
                stopped = true;
                break;
            }
            if cards.usable != data.active + data.queued || cards.victory_points != data.victory_pts
            {
                issues.push(fail(
                    "dev_cards",
                    idx,
                    json!({"player":p,"engine":data,"colonist":cards}),
                ));
                stopped = true;
                break;
            }
        }
        if stopped {
            break;
        }
    }
    if !stopped && !input["conversion_error"].is_null() {
        issues.push(json!({"kind":"conversion","source_index":input["conversion_error"]["source_index"],"detail":input["conversion_error"]["reason"]}));
    }
    // End-state winner is independently checked rather than injected as proof.
    if !stopped
        && input["conversion_error"].is_null()
        && input["winner_score"].as_u64().unwrap_or(0) >= 10
    {
        let winner = GameQuery::new(engine.table(), engine.index())
            .check_win_condition(engine.state().turn.get_turn_index())
            .map(|p| p.index());
        if json!(winner) != input["winner"] {
            issues.push(fail(
                "winner",
                input["source_events"].as_u64().unwrap() as usize,
                json!({"engine":winner,"colonist":input["winner"]}),
            ));
        }
    }
    if !stopped && input["conversion_error"].is_null() {
        if let Some(winner) = input["winner"].as_u64() {
            apply(
                &mut engine,
                &GameEvent::GameEnded {
                    result: catan_core::gameplay::game::run::GameResult::Win(pid(winner as usize)),
                },
                input["source_events"].as_u64().unwrap() as usize,
            )?;
            applied += 1;
        }
    }
    {
        let restored = GameEngine::from_snapshot(
            engine.snapshot(),
            engine.table().board.clone(),
            RunOptions::default(),
        )
        .map_err(|error| format!("restore snapshot: {error:?}"))?;
        if engine.index() != restored.index() {
            issues.push(fail("snapshot_index_rebuild",input["source_events"].as_u64().unwrap() as usize,json!({"live_road_owner":engine.index().longest_road_owner,"restored_road_owner":restored.index().longest_road_owner})));
        }
    }
    if let Some(dir) = &export {
        fs::write(
            dir.join("final-state.json"),
            serde_json::to_vec_pretty(&engine.snapshot()).unwrap(),
        )
        .map_err(|e| e.to_string())?;
        let replayed =
            catan_runtime::replay::replay_to_event_seq(dir, applied, RunOptions::default())
                .map_err(|e| format!("round trip: {e}"))?;
        if engine.index() != replayed.index()
            || serde_json::to_value(engine.snapshot()).unwrap()
                != serde_json::to_value(replayed.snapshot()).unwrap()
        {
            return Err("round trip state mismatch".into());
        }
    }
    Ok(
        json!({"id":input["id"],"status":if stopped {"stopped"} else if input["conversion_error"].is_null(){"complete"}else{"conversion_blocked"},"applied_events":applied,"checked_boundaries":checks,"issues":issues,"round_trip":export.is_some(),"winner_score":input["winner_score"]}),
    )
}
fn main() {
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        let result = match serde_json::from_str::<Value>(&line) {
            Ok(v) => match run(&v) {
                Ok(r) => r,
                Err(e) => json!({"id":v["id"],"status":"error","error":e}),
            },
            Err(e) => json!({"status":"error","error":e.to_string()}),
        };
        println!("{result}");
        io::stdout().flush().unwrap();
    }
}
