use std::{
    cell::RefCell,
    env,
    io::{self, Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Child, Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

use catan_core::gameplay::{
    game::{input::DecisionToken, output::GameOutput},
    primitives::player::PlayerId,
};
use catan_runtime::{
    graph_policy::decision::{FrameKey, GraphFrame, HostDecision},
    sync_host::{Seat, SeatCommand, SeatCommandBuffer, SeatFrame},
};
use serde::{Deserialize, Serialize};

use crate::{config::GraphPolicyConfig, read_frame, write_frame};

const PROTOCOL_VERSION: u32 = 1;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const INFERENCE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request<'a, S: Serialize> {
    Init {
        version: u32,
        spec: &'a S,
        checkpoint: &'a std::path::Path,
        policy_seed: u64,
    },
    Decide {
        frame: &'a GraphFrame,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Ready { version: u32 },
    Action { key: FrameKey, action_id: i64 },
    Error { message: String },
}

pub struct GraphWorker {
    child: Child,
    stream: UnixStream,
}

impl GraphWorker {
    pub fn start(config: &GraphPolicyConfig, spec: &impl Serialize) -> Result<Self, String> {
        let startup_error =
            |error: io::Error| format!("GraphPolicy worker startup failed: {error}");
        let (stream, worker_stream) = UnixStream::pair().map_err(startup_error)?;
        let input: OwnedFd = worker_stream.try_clone().map_err(startup_error)?.into();
        let output: OwnedFd = worker_stream.into();
        let inherited_path = env::var_os("PYTHONPATH");
        let python_path = env::join_paths(
            std::iter::once(config.python_path.clone()).chain(
                inherited_path
                    .as_ref()
                    .into_iter()
                    .flat_map(env::split_paths),
            ),
        )
        .map_err(|error| {
            format!("GraphPolicy worker startup failed: invalid PYTHONPATH: {error}")
        })?;
        let child = Command::new(&config.python)
            .args(["-B", "-u", "-m", "diplom_graph_policy.remote_worker"])
            .env("PYTHONPATH", python_path)
            .env("JAX_PLATFORMS", "cpu")
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(output))
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| {
                format!(
                    "GraphPolicy worker startup failed running {}: {error}",
                    config.python.display()
                )
            })?;
        let mut worker = Self { child, stream };
        let reply = exchange(
            &mut worker.stream,
            &Request::Init {
                version: PROTOCOL_VERSION,
                spec,
                checkpoint: &config.checkpoint,
                policy_seed: config.policy_seed,
            },
            STARTUP_TIMEOUT,
        )
        .map_err(|error| format!("GraphPolicy worker startup failed: {error}"))?;
        match reply {
            Reply::Ready {
                version: PROTOCOL_VERSION,
            } => {
                log::info!(
                    "GraphPolicy worker ready (PID {}), checkpoint {}",
                    worker.child.id(),
                    config.checkpoint.display()
                );
                Ok(worker)
            }
            Reply::Error { message } => {
                Err(format!("GraphPolicy worker startup failed: {message}"))
            }
            _ => Err(
                "GraphPolicy worker startup failed: protocol error, expected versioned readiness"
                    .into(),
            ),
        }
    }

    fn choose(&mut self, frame: &GraphFrame) -> Result<u32, String> {
        let reply = exchange(
            &mut self.stream,
            &Request::<()>::Decide { frame },
            INFERENCE_TIMEOUT,
        )?;
        action_from_reply(reply, frame.key)
    }
}

impl Drop for GraphWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn action_from_reply(reply: Reply, expected_key: FrameKey) -> Result<u32, String> {
    match reply {
        Reply::Action { key, action_id } if key == expected_key => u32::try_from(action_id)
            .map_err(|_| format!("GraphPolicy worker returned illegal action ID {action_id}")),
        Reply::Action { key, .. } => Err(format!(
            "GraphPolicy worker protocol error: expected decision {expected_key:?}, got {key:?}"
        )),
        Reply::Error { message } => Err(format!("GraphPolicy worker inference failed: {message}")),
        Reply::Ready { .. } => Err("GraphPolicy worker protocol error: expected an action".into()),
    }
}

fn exchange(
    stream: &mut UnixStream,
    request: &impl Serialize,
    timeout: Duration,
) -> Result<Reply, String> {
    let mut stream = DeadlineStream {
        stream,
        deadline: Instant::now() + timeout,
    };
    write_frame(&mut stream, request).map_err(|error| exchange_error("sending request", error))?;
    read_frame(&mut stream).map_err(|error| exchange_error("reading reply", error))
}

fn exchange_error(operation: &str, error: io::Error) -> String {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            format!("GraphPolicy worker timeout while {operation}")
        }
        _ => format!("GraphPolicy worker protocol error while {operation}: {error}"),
    }
}

struct DeadlineStream<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl DeadlineStream<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(remaining)
    }
}

impl Read for DeadlineStream<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(buffer)
    }
}

impl Write for DeadlineStream<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

pub struct GraphSeat {
    player_id: PlayerId,
    worker: Rc<RefCell<GraphWorker>>,
    decision: HostDecision,
    submitted: Option<DecisionToken>,
}

impl GraphSeat {
    pub fn new(player_id: PlayerId, worker: Rc<RefCell<GraphWorker>>) -> Self {
        Self {
            player_id,
            worker,
            decision: HostDecision::default(),
            submitted: None,
        }
    }
}

impl Seat for GraphSeat {
    fn player_id(&self) -> PlayerId {
        self.player_id
    }

    fn on_frame(&mut self, frame: SeatFrame<'_>, commands: &mut SeatCommandBuffer) {
        match frame.output {
            GameOutput::DecisionOpened(request) if request.player_id() == self.player_id => {
                let worker = &self.worker;
                match self
                    .decision
                    .respond(&frame, request, |frame| worker.borrow_mut().choose(frame))
                {
                    Ok(response) => {
                        self.submitted = Some(response.token);
                        log::debug!(
                            "GraphPolicy seat {} submitted {:?} for decision {:?}",
                            self.player_id,
                            request.kind(),
                            request.id()
                        );
                        commands.push(SeatCommand { response });
                    }
                    Err(error) => commands.fail(format!(
                        "GraphPolicy seat {} on {:?} (decision {:?}): {error}",
                        self.player_id,
                        request.kind(),
                        request.id()
                    )),
                }
            }
            GameOutput::CommandRejected { token, reason } if self.submitted == Some(*token) => {
                commands.fail(format!(
                    "GraphPolicy seat {} submitted an illegal native action for decision {:?}: {reason:?}",
                    self.player_id, token.id
                ));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_worker_timeout_and_malformed_reply() {
        let (mut host, mut worker) = UnixStream::pair().unwrap();
        let error = exchange(&mut host, &(), Duration::from_millis(30)).unwrap_err();
        assert!(error.contains("timeout while reading reply"), "{error}");

        write_frame(&mut worker, &"not a protocol message").unwrap();
        let error = exchange(&mut host, &(), Duration::from_secs(1)).unwrap_err();
        assert!(
            error.contains("protocol error while reading reply"),
            "{error}"
        );
    }

    #[test]
    fn requires_matching_decision_key_and_valid_action_id_type() {
        let key = FrameKey {
            episode_id: 0,
            decision_seq: 4,
            actor: PlayerId::new(1),
        };
        let other_key = FrameKey {
            actor: PlayerId::new(2),
            ..key
        };
        assert!(
            action_from_reply(
                Reply::Action {
                    key: other_key,
                    action_id: 8
                },
                key
            )
            .unwrap_err()
            .contains("protocol error")
        );
        assert!(
            action_from_reply(Reply::Action { key, action_id: -1 }, key)
                .unwrap_err()
                .contains("illegal action ID")
        );
        assert_eq!(
            action_from_reply(Reply::Action { key, action_id: 8 }, key),
            Ok(8)
        );
    }
}
