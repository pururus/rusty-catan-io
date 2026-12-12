//! Synchronous collector with thread-local Rust games.

mod slot;

use std::{
    collections::HashMap,
    ops::AddAssign,
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
};

use catan_core::gameplay::{
    game::run::{DEFAULT_MAX_INVALID_ACTIONS, DEFAULT_MAX_TURNS},
    primitives::player::PlayerId,
};
use catan_runtime::graph_policy::{
    decision::{FrameKey, GraphError},
    session::SessionConfig,
};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyDict, PyList},
};
use slot::{Slot, SlotUpdate};

use super::{frame, spec_json, step_result};

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Counters {
    native_commands: u64,
    model_decisions: u64,
    opponent_decisions: u64,
    wins: u64,
    limits: u64,
    failures: u64,
}

impl AddAssign for Counters {
    fn add_assign(&mut self, other: Self) {
        self.native_commands += other.native_commands;
        self.model_decisions += other.model_decisions;
        self.opponent_decisions += other.opponent_decisions;
        self.wins += other.wins;
        self.limits += other.limits;
        self.failures += other.failures;
    }
}

#[derive(Clone, Copy)]
struct BatchAction {
    slot_id: u32,
    key: FrameKey,
    action_id: u32,
}

type ActionInput = (u32, u64, u64, u8, u32);
#[pyclass(module = "catan_py")]
pub(super) struct BatchEnv {
    collector: Collector,
    config: SessionConfig,
}

#[pymethods]
impl BatchEnv {
    #[new]
    #[pyo3(signature = (batch_size, num_workers, *, max_turns=Some(DEFAULT_MAX_TURNS), max_invalid_actions=Some(DEFAULT_MAX_INVALID_ACTIONS)))]
    fn new(
        py: Python<'_>,
        batch_size: u32,
        num_workers: usize,
        max_turns: Option<u64>,
        max_invalid_actions: Option<u64>,
    ) -> PyResult<Self> {
        let config = SessionConfig {
            domestic_trade_enabled: false,
            max_turns,
            max_invalid_actions,
            ..SessionConfig::default()
        };
        let collector = py
            .detach(|| Collector::new(batch_size, num_workers, &config))
            .map_err(batch_error)?;
        Ok(Self { collector, config })
    }

    fn spec_json(&self) -> PyResult<String> {
        spec_json(&self.config)
    }

    fn reset<'py>(&mut self, py: Python<'py>, seed: u64) -> PyResult<Bound<'py, PyList>> {
        let previous = self.collector.counters;
        let updates = py
            .detach(|| self.collector.reset(seed))
            .map_err(batch_error)?;
        let output = updates
            .into_iter()
            .map(|update| Ok((update.slot_id, frame(py, update.next_frame)?)))
            .collect();
        self.finish_output(py, previous, output)
    }

    fn step<'py>(
        &mut self,
        py: Python<'py>,
        actions: Vec<ActionInput>,
    ) -> PyResult<Bound<'py, PyList>> {
        let actions = actions
            .into_iter()
            .map(
                |(slot_id, episode_id, decision_seq, actor, action_id)| BatchAction {
                    slot_id,
                    key: FrameKey {
                        episode_id,
                        decision_seq,
                        actor: PlayerId::new(actor),
                    },
                    action_id,
                },
            )
            .collect();
        let previous = self.collector.counters;
        let updates = py
            .detach(|| self.collector.step(actions))
            .map_err(batch_error)?;
        let output = updates
            .into_iter()
            .map(|update| {
                let mut transition = update
                    .transition
                    .ok_or_else(|| PyRuntimeError::new_err("missing batch transition"))?;
                transition.next_frame = Some(update.next_frame);
                Ok((update.slot_id, step_result(py, transition)?))
            })
            .collect();
        self.finish_output(py, previous, output)
    }

    fn counters(&self) -> (u64, u64, u64, u64, u64, u64) {
        let counts = self.collector.counters;
        (
            counts.native_commands,
            counts.model_decisions,
            counts.opponent_decisions,
            counts.wins,
            counts.limits,
            counts.failures,
        )
    }

    fn close(&mut self, py: Python<'_>) {
        py.detach(|| self.collector.close());
    }
}

impl BatchEnv {
    fn finish_output<'py>(
        &mut self,
        py: Python<'py>,
        previous: Counters,
        output: PyResult<Vec<(u32, Bound<'py, PyDict>)>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let output = output.and_then(|items| PyList::new(py, items));
        if output.is_err() {
            self.collector.counters = previous;
            self.collector
                .fail("could not convert batch output".to_owned());
        }
        output
    }
}

#[derive(Debug)]
enum BatchError {
    Input(String),
    Runtime(String),
}

fn batch_error(error: BatchError) -> PyErr {
    match error {
        BatchError::Input(message) => PyValueError::new_err(message),
        BatchError::Runtime(message) => PyRuntimeError::new_err(message),
    }
}

struct Ready {
    key: FrameKey,
    mask: Vec<bool>,
}

enum State {
    New,
    Ready(Vec<Ready>),
    Failed(String),
    Closed,
}

struct Collector {
    batch_size: u32,
    workers: Vec<Worker>,
    state: State,
    counters: Counters,
}

impl Collector {
    fn new(
        batch_size: u32,
        num_workers: usize,
        config: &SessionConfig,
    ) -> Result<Self, BatchError> {
        if batch_size == 0 || num_workers == 0 {
            return Err(BatchError::Input(
                "batch_size and num_workers must be positive".to_owned(),
            ));
        }
        let workers = (0..num_workers.min(batch_size as usize))
            .map(|index| Worker::start(index, config.clone()))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            batch_size,
            workers,
            state: State::New,
            counters: Counters::default(),
        })
    }

    fn reset(&mut self, seed: u64) -> Result<Vec<SlotUpdate>, BatchError> {
        self.check_open()?;
        if !matches!(self.state, State::New) {
            return Err(BatchError::Runtime(
                "reset can only be called once; create a new BatchEnv to restart".to_owned(),
            ));
        }
        let worker_count = self.workers.len();
        let jobs = (0..worker_count).map(|worker| Job::Reset {
            seed,
            slots: (worker as u32..self.batch_size).step_by(worker_count),
        });
        let updates = self.dispatch(jobs);
        self.publish(updates)
    }

    fn step(&mut self, actions: Vec<BatchAction>) -> Result<Vec<SlotUpdate>, BatchError> {
        self.check_open()?;
        let State::Ready(ready) = &self.state else {
            return Err(BatchError::Runtime(
                "reset must be called before step".to_owned(),
            ));
        };
        let worker_count = self.workers.len();
        let mut grouped = vec![Vec::new(); worker_count];
        let mut seen = vec![false; ready.len()];
        for action in actions {
            let slot_id = action.slot_id as usize;
            let expected = ready
                .get(slot_id)
                .ok_or_else(|| BatchError::Input(format!("unknown slot {}", action.slot_id)))?;
            if seen[slot_id] {
                return Err(BatchError::Input(format!(
                    "duplicate slot {}",
                    action.slot_id
                )));
            }
            seen[slot_id] = true;
            if action.key != expected.key {
                return Err(BatchError::Input(format!(
                    "StaleFrame for slot {}: expected {:?}, got {:?}",
                    action.slot_id, expected.key, action.key
                )));
            }
            if !expected
                .mask
                .get(action.action_id as usize)
                .copied()
                .unwrap_or(false)
            {
                return Err(BatchError::Input(format!(
                    "MaskedAction({}) for slot {}",
                    action.action_id, action.slot_id
                )));
            }
            grouped[slot_id % worker_count].push(action);
        }
        if let Some(slot_id) = seen.iter().position(|present| !present) {
            return Err(BatchError::Input(format!(
                "missing action for slot {slot_id}"
            )));
        }
        let updates = self.dispatch(grouped.into_iter().map(Job::Step));
        self.publish(updates)
    }

    fn dispatch(&self, jobs: impl IntoIterator<Item = Job>) -> Result<Vec<SlotUpdate>, String> {
        let replies: Vec<_> = self
            .workers
            .iter()
            .zip(jobs)
            .map(|(worker, job)| worker.send(job))
            .collect();
        let mut updates = Vec::with_capacity(self.batch_size as usize);
        let mut failure = None;
        // Drain every dispatched job before reporting a failure to the caller.
        for (index, receiver) in replies.into_iter().enumerate() {
            let reply = receiver
                .and_then(|receiver| receiver.recv().ok())
                .unwrap_or_else(|| Err(format!("batch worker {index} stopped")));
            match reply {
                Ok(mut result) => updates.append(&mut result),
                Err(message) => {
                    failure.get_or_insert(message);
                }
            }
        }
        if let Some(message) = failure {
            return Err(message);
        }
        updates.sort_unstable_by_key(|update| update.slot_id);
        Ok(updates)
    }

    fn publish(
        &mut self,
        updates: Result<Vec<SlotUpdate>, String>,
    ) -> Result<Vec<SlotUpdate>, BatchError> {
        let updates = match updates {
            Ok(updates) => updates,
            Err(message) => return Err(self.fail(message)),
        };
        self.state = State::Ready(
            updates
                .iter()
                .map(|update| {
                    self.counters += update.counters;
                    Ready {
                        key: update.next_frame.key,
                        mask: update.next_frame.mask.clone(),
                    }
                })
                .collect(),
        );
        Ok(updates)
    }

    fn fail(&mut self, message: String) -> BatchError {
        self.counters.failures += 1;
        let message = format!(
            "{message}; collector stopped, discard the failed batch and create a new BatchEnv"
        );
        self.state = State::Failed(message.clone());
        BatchError::Runtime(message)
    }

    fn check_open(&self) -> Result<(), BatchError> {
        match &self.state {
            State::Failed(message) => Err(BatchError::Runtime(message.clone())),
            State::Closed => Err(BatchError::Runtime("BatchEnv is closed".to_owned())),
            State::New | State::Ready(_) => Ok(()),
        }
    }

    fn close(&mut self) {
        self.state = State::Closed;
        self.workers.clear();
    }
}

enum Job {
    Reset {
        seed: u64,
        slots: std::iter::StepBy<std::ops::Range<u32>>,
    },
    Step(Vec<BatchAction>),
}

type Reply = Result<Vec<SlotUpdate>, String>;

struct Request {
    job: Job,
    reply: Sender<Reply>,
}

struct Worker {
    requests: Option<Sender<Request>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(index: usize, config: SessionConfig) -> Result<Self, BatchError> {
        let (requests, receiver) = mpsc::channel::<Request>();
        let thread = thread::Builder::new()
            .name(format!("catan-batch-{index}"))
            .spawn(move || worker_loop(config, receiver))
            .map_err(|error| {
                BatchError::Runtime(format!("cannot spawn batch worker {index}: {error}"))
            })?;
        Ok(Self {
            requests: Some(requests),
            thread: Some(thread),
        })
    }

    fn send(&self, job: Job) -> Option<Receiver<Reply>> {
        let (reply, receiver) = mpsc::channel();
        self.requests.as_ref()?.send(Request { job, reply }).ok()?;
        Some(receiver)
    }

    fn shutdown(&mut self) {
        self.requests.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct WorkerFailure {
    message: String,
    // The full engine error and the failed GraphSession remain inside the worker.
    _cause: GraphError,
}

fn worker_loop(config: SessionConfig, requests: Receiver<Request>) {
    let mut slots = HashMap::new();
    let mut failure: Option<WorkerFailure> = None;
    for Request { job, reply } in requests {
        let response = match &failure {
            Some(failed) => Err(failed.message.clone()),
            None => match execute(job, &config, &mut slots) {
                Ok(updates) => Ok(updates),
                Err(failed) => {
                    let message = failed.message.clone();
                    failure = Some(failed);
                    Err(message)
                }
            },
        };
        let _ = reply.send(response);
    }
}

fn execute(
    job: Job,
    config: &SessionConfig,
    owned: &mut HashMap<u32, Slot>,
) -> Result<Vec<SlotUpdate>, WorkerFailure> {
    match job {
        Job::Reset { seed, slots } => slots
            .map(|slot_id| {
                owned
                    .entry(slot_id)
                    .or_insert_with(|| Slot::new(slot_id, seed))
                    .reset(config)
                    .map_err(|cause| WorkerFailure {
                        message: format!("cannot start batch slot {slot_id}, episode 0"),
                        _cause: cause,
                    })
            })
            .collect(),
        Job::Step(actions) => actions
            .into_iter()
            .map(|action| {
                owned
                    .get_mut(&action.slot_id)
                    .ok_or(GraphError::Invariant("batch worker does not own the slot"))
                    .and_then(|slot| slot.step(config, action))
                    .map_err(|cause| WorkerFailure {
                        message: format!(
                            "cannot advance batch slot {} at {:?}",
                            action.slot_id, action.key
                        ),
                        _cause: cause,
                    })
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_failure_stops_the_collector_without_publishing_a_partial_batch() {
        let config = SessionConfig {
            domestic_trade_enabled: false,
            ..SessionConfig::default()
        };
        let mut collector = Collector::new(2, 2, &config).unwrap();
        let frames = collector.reset(1).unwrap();
        let actions: Vec<_> = frames
            .iter()
            .map(|update| BatchAction {
                slot_id: update.slot_id,
                key: update.next_frame.key,
                action_id: update
                    .next_frame
                    .mask
                    .iter()
                    .position(|value| *value)
                    .unwrap() as u32,
            })
            .collect();
        let before = collector.counters;
        collector.workers[1].shutdown();
        assert!(collector.workers[1].thread.is_none());

        assert!(matches!(
            collector.step(actions.clone()),
            Err(BatchError::Runtime(message)) if message.contains("worker 1 stopped")
        ));
        assert_eq!(
            collector.counters,
            Counters {
                failures: 1,
                ..before
            }
        );
        assert!(matches!(
            collector.step(actions),
            Err(BatchError::Runtime(message)) if message.contains("collector stopped")
        ));
        assert!(collector.reset(1).is_err());
        collector.close();
        collector.close();
        assert!(collector.workers.is_empty());
    }
}
