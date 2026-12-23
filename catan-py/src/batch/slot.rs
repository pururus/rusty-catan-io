use catan_core::gameplay::primitives::player::PlayerId;
use catan_runtime::graph_policy::{
    decision::{FrameKey, GraphError, GraphFrame, GraphSession, GraphStep},
    session::{EpisodeOutcome, SEAT_COUNT, SessionConfig},
};
use rand::{RngExt, SeedableRng, rngs::SmallRng};

use super::{BatchAction, Counters};

pub(super) struct SlotUpdate {
    pub slot_id: u32,
    pub transition: Option<GraphStep>,
    pub next_frame: GraphFrame,
    pub counters: Counters,
}

pub(super) struct Slot {
    id: u32,
    base_seed: u64,
    episode: Option<Episode>,
}

impl Slot {
    pub fn new(id: u32, base_seed: u64) -> Self {
        Self {
            id,
            base_seed,
            episode: None,
        }
    }

    pub fn reset(&mut self, config: &SessionConfig) -> Result<SlotUpdate, GraphError> {
        let (next_frame, counters) = self.start(config, 0)?;
        Ok(SlotUpdate {
            slot_id: self.id,
            transition: None,
            next_frame,
            counters,
        })
    }

    pub fn step(
        &mut self,
        config: &SessionConfig,
        action: BatchAction,
    ) -> Result<SlotUpdate, GraphError> {
        let episode = self.episode.as_mut().ok_or(GraphError::NoFrame)?;
        let native = episode.session.frame().ok_or(GraphError::NoFrame)?.key;
        let current = episode.external_key(native);
        if action.key != current {
            return Err(GraphError::StaleFrame {
                supplied: action.key,
                current,
            });
        }

        let mut transition =
            episode
                .session
                .step_for_observer(native, action.action_id, episode.learner)?;
        transition.acted_key = current;
        transition.next_frame = None;
        let mut counters = Counters {
            native_commands: transition.native_commands as u64,
            model_decisions: 1,
            ..Counters::default()
        };
        counters += episode.advance_opponents(Some(&mut transition))?;

        let next_frame = if let Some(outcome) = transition.outcome {
            match outcome {
                EpisodeOutcome::Win(_) => counters.wins += 1,
                EpisodeOutcome::LimitReached { .. } => counters.limits += 1,
            }
            let next_id = current
                .episode_id
                .checked_add(1)
                .ok_or(GraphError::Invariant("batch episode ID exhausted"))?;
            let (frame, prefix) = self.start(config, next_id)?;
            counters += prefix;
            frame
        } else {
            episode.sequence = episode
                .sequence
                .checked_add(1)
                .ok_or(GraphError::Invariant("batch decision sequence exhausted"))?;
            episode.frame()?
        };
        Ok(SlotUpdate {
            slot_id: self.id,
            transition: Some(transition),
            next_frame,
            counters,
        })
    }

    fn start(
        &mut self,
        config: &SessionConfig,
        episode_id: u64,
    ) -> Result<(GraphFrame, Counters), GraphError> {
        let session = GraphSession::new(SessionConfig {
            seed: episode_seed(self.base_seed, self.id, episode_id),
            episode_id,
            ..config.clone()
        })?;
        let seat_count = SEAT_COUNT as u64;
        let learner = PlayerId::new(
            ((u64::from(self.id) % seat_count + episode_id % seat_count) % seat_count) as u8,
        );
        let rngs = std::array::from_fn(|seat| {
            let seed = session
                .opponent_seed(PlayerId::new(seat as u8))
                .expect("opponent seed exists for each configured seat");
            SmallRng::seed_from_u64(seed)
        });
        let episode = self.episode.insert(Episode {
            session,
            learner,
            rngs,
            sequence: 0,
        });
        let counters = episode.advance_opponents(None)?;
        Ok((episode.frame()?, counters))
    }
}

struct Episode {
    session: GraphSession,
    learner: PlayerId,
    rngs: [SmallRng; SEAT_COUNT],
    sequence: u64,
}

impl Episode {
    fn external_key(&self, native: FrameKey) -> FrameKey {
        FrameKey {
            decision_seq: self.sequence,
            ..native
        }
    }

    fn frame(&self) -> Result<GraphFrame, GraphError> {
        let mut frame = self.session.frame().cloned().ok_or(GraphError::NoFrame)?;
        if frame.key.actor != self.learner {
            return Err(GraphError::Invariant("batch frame has the wrong actor"));
        }
        frame.key = self.external_key(frame.key);
        Ok(frame)
    }

    fn advance_opponents(
        &mut self,
        mut transition: Option<&mut GraphStep>,
    ) -> Result<Counters, GraphError> {
        let mut counters = Counters::default();
        while let Some(frame) = self.session.frame() {
            let key = frame.key;
            if key.actor == self.learner {
                break;
            }
            let mut legal = frame
                .mask
                .iter()
                .enumerate()
                .filter_map(|(id, allowed)| allowed.then_some(id as u32));
            let count = legal.clone().count();
            if count == 0 {
                return Err(GraphError::Invariant("opponent has no legal action"));
            }
            let rng = &mut self.rngs[key.actor.index()];
            let action_id = legal
                .nth(rng.random_range(0..count))
                .expect("rank is within the legal actions");
            let step = self
                .session
                .step_for_observer(key, action_id, self.learner)?;
            counters.native_commands += step.native_commands as u64;
            counters.opponent_decisions += 1;
            if let Some(transition) = transition.as_deref_mut() {
                transition.native_commands += step.native_commands;
                transition.events.extend(step.events);
                for (total, reward) in transition.rewards.iter_mut().zip(step.rewards) {
                    *total += reward;
                }
                transition.outcome = step.outcome;
            }
        }
        Ok(counters)
    }
}

fn episode_seed(base_seed: u64, slot_id: u32, episode_id: u64) -> u64 {
    // Mix slot and episode separately so their values are independent of worker assignment.
    fn mix(input: u64) -> u64 {
        let first = (input ^ (input >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let second = (first ^ (first >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        second ^ (second >> 31)
    }

    let slot = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(u64::from(slot_id) + 1);
    mix(mix(base_seed.wrapping_add(slot)) ^ mix(episode_id))
}
