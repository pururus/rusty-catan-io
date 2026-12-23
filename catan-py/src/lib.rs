//! Python API for single-game and batched Rust GraphPolicy sessions.

mod batch;

use catan_core::gameplay::{
    game::run::{DEFAULT_MAX_INVALID_ACTIONS, DEFAULT_MAX_TURNS},
    primitives::player::PlayerId,
};
use catan_runtime::graph_policy::{
    decision::{Action, FrameKey, GraphError, GraphFrame, GraphSession, GraphStep, SHAPING_VP},
    observation::GraphSpec,
    session::{EpisodeOutcome, SEAT_COUNT, SEED_VERSION, SessionConfig},
};
use numpy::{IntoPyArray, PyArray2, PyArrayMethods};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::PyDict,
};
use serde::Serialize;

const RULES_VERSION: u32 = 1;

#[derive(Serialize)]
struct SessionSpec {
    #[serde(flatten)]
    graph: GraphSpec,
    rules_version: u32,
    seed_version: u32,
    seat_count: usize,
    visibility: &'static str,
    domestic_trade_enabled: bool,
    max_turns: Option<u64>,
    max_invalid_actions: Option<u64>,
}

#[pyclass(module = "catan_py", unsendable)]
struct Session {
    config: SessionConfig,
    current: Option<GraphSession>,
}

#[pymethods]
impl Session {
    #[new]
    #[pyo3(signature = (*, domestic_trade_enabled, max_turns=Some(DEFAULT_MAX_TURNS), max_invalid_actions=Some(DEFAULT_MAX_INVALID_ACTIONS)))]
    fn new(
        domestic_trade_enabled: bool,
        max_turns: Option<u64>,
        max_invalid_actions: Option<u64>,
    ) -> PyResult<Self> {
        if domestic_trade_enabled {
            return Err(graph_error(GraphError::DomesticTradeEnabled));
        }
        Ok(Self {
            config: SessionConfig {
                domestic_trade_enabled,
                max_turns,
                max_invalid_actions,
                ..SessionConfig::default()
            },
            current: None,
        })
    }

    fn spec_json(&self) -> PyResult<String> {
        spec_json(&self.config)
    }

    fn reset<'py>(&mut self, py: Python<'py>, seed: u64) -> PyResult<Bound<'py, PyDict>> {
        let episode_id = match &self.current {
            None => 0,
            Some(current) => current
                .config()
                .episode_id
                .checked_add(1)
                .ok_or_else(|| PyRuntimeError::new_err("episode ID exhausted"))?,
        };
        let next = GraphSession::new(SessionConfig {
            episode_id,
            seed,
            ..self.config.clone()
        })
        .map_err(graph_error)?;
        let output = frame(
            py,
            next.frame()
                .cloned()
                .ok_or_else(|| graph_error(GraphError::NoFrame))?,
        )?;
        self.current = Some(next);
        Ok(output)
    }

    fn step<'py>(
        &mut self,
        py: Python<'py>,
        episode_id: u64,
        decision_seq: u64,
        actor: u8,
        action_id: u32,
    ) -> PyResult<Bound<'py, PyDict>> {
        let current = self
            .current
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("reset must be called before step"))?;
        let key = FrameKey {
            episode_id,
            decision_seq,
            actor: PlayerId::new(actor),
        };
        let step = current.step(key, action_id).map_err(graph_error)?;
        step_result(py, step)
    }
}

fn spec_json(config: &SessionConfig) -> PyResult<String> {
    json(&SessionSpec {
        graph: GraphSpec::base().map_err(graph_error)?,
        rules_version: RULES_VERSION,
        seed_version: SEED_VERSION,
        seat_count: SEAT_COUNT,
        visibility: "human",
        domestic_trade_enabled: config.domestic_trade_enabled,
        max_turns: config.max_turns,
        max_invalid_actions: config.max_invalid_actions,
    })
}

fn graph_error(error: GraphError) -> PyErr {
    match error {
        GraphError::DomesticTradeEnabled => PyValueError::new_err(
            "GraphPolicy v1 requires domestic_trade_enabled=False; use catan-runtime for native trading",
        ),
        GraphError::StaleFrame { .. } | GraphError::MaskedAction(_) => {
            PyValueError::new_err(format!("{error:?}"))
        }
        _ => PyRuntimeError::new_err(format!("{error:?}")),
    }
}

fn json(value: &impl Serialize) -> PyResult<String> {
    serde_json::to_string(value).map_err(|error| PyRuntimeError::new_err(error.to_string()))
}

fn frame_key(key: FrameKey) -> (u64, u64, u8) {
    (key.episode_id, key.decision_seq, key.actor.get())
}

fn matrix<const WIDTH: usize>(
    py: Python<'_>,
    values: Vec<[f32; WIDTH]>,
) -> PyResult<Bound<'_, PyArray2<f32>>> {
    let rows = values.len();
    values
        .into_flattened()
        .into_pyarray(py)
        .reshape([rows, WIDTH])
}

fn frame(py: Python<'_>, frame: GraphFrame) -> PyResult<Bound<'_, PyDict>> {
    let observation = PyDict::new(py);
    observation.set_item("nodes", matrix(py, frame.observation.nodes)?)?;
    observation.set_item("edges", matrix(py, frame.observation.edges)?)?;
    observation.set_item("hexes", matrix(py, frame.observation.hexes)?)?;
    observation.set_item("global_features", frame.observation.global.into_pyarray(py))?;

    let result = PyDict::new(py);
    result.set_item("key", frame_key(frame.key))?;
    result.set_item("observation", observation)?;
    result.set_item("mask", frame.mask.into_pyarray(py))?;
    Ok(result)
}

fn outcome(py: Python<'_>, result: EpisodeOutcome) -> PyResult<Bound<'_, PyDict>> {
    let outcome = PyDict::new(py);
    match result {
        EpisodeOutcome::Win(winner) => {
            outcome.set_item("kind", "win")?;
            outcome.set_item("winner", winner.get())?;
        }
        EpisodeOutcome::LimitReached { turns } => {
            outcome.set_item("kind", "limit")?;
            outcome.set_item("turns", turns)?;
        }
    }
    Ok(outcome)
}

fn step_result(py: Python<'_>, step: GraphStep) -> PyResult<Bound<'_, PyDict>> {
    let transition = PyDict::new(py);
    transition.set_item("key", frame_key(step.acted_key))?;
    transition.set_item("action_id", step.action_id)?;
    transition.set_item("events_json", json(&step.events)?)?;
    transition.set_item("native_commands", step.native_commands)?;
    transition.set_item("rewards", step.rewards.to_vec().into_pyarray(py))?;
    transition.set_item(
        "outcome",
        step.outcome.map(|result| outcome(py, result)).transpose()?,
    )?;

    let result = PyDict::new(py);
    result.set_item("transition", transition)?;
    result.set_item(
        "next_frame",
        step.next_frame.map(|next| frame(py, next)).transpose()?,
    )?;
    Ok(result)
}

#[pyfunction]
fn describe_action(action_id: u32) -> PyResult<String> {
    Action::decode(action_id)
        .map(|action| format!("{action:?}"))
        .map_err(|error| PyValueError::new_err(format!("{error:?}")))
}

#[pymodule]
fn catan_py(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add("SHAPING_VP", SHAPING_VP)?;
    module.add_class::<Session>()?;
    module.add_class::<batch::BatchEnv>()?;
    module.add_function(wrap_pyfunction!(describe_action, module)?)?;
    Ok(())
}
