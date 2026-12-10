//! Host session orchestration for the remote TUI.
//!
//! Owns the Unix socket lifecycle, handshake, host-frame loop, decision dispatch,
//! shutdown handling, and request/response logging.

use std::{io, os::unix::net::UnixStream, path::Path as FsPath, time::Duration};

use catan_core::gameplay::game::command::{
    ChooseRobbedPlayerCommand, DiscardHalfCommand, InitialPlacementCommand, MoveRobberCommand,
    PostDevCardCommand, TradeAnswer,
};
use catan_core::gameplay::game::output::{CommandRejectionReason, GameOutput};
use catan_core::gameplay::game::projection::{GameProjection, game_projection_summary};
use catan_core::gameplay::game::{
    decision::DecisionKind,
    input::{PlayerCommand, TradeCommand, TradeResponseCommand},
};

use catan_tui::{
    input::{
        read_hex, read_init_action, read_initial_road, read_initial_settlement,
        read_post_dice_action, read_regular_action, read_robbed_player, read_trade_owner_action,
        read_trade_response_action,
    },
    tui::{CliUi, CliViewMode, ControlInput, FinalGameSummaryView, FinalPlayerSummaryView},
};

use crate::{
    frame::{NonblockingFrameReader, read_frame, write_frame},
    protocol::{
        ClientMessage, DecisionRequestFrame, DecisionResponseFrame, HostMessage, RemoteRole,
    },
    tui_logging::init_socket_logger,
};

pub fn run(socket: &FsPath, _role: &str) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|err| format!("failed to connect to {}: {err}", socket.display()))?;
    let log_stream = stream
        .try_clone()
        .map_err(|err| format!("failed to clone remote stream for logging: {err}"))?;
    init_socket_logger(log_stream);
    log::trace!("Starting CLI with socket: {}", socket.display());
    let role = match read_frame::<HostMessage>(&mut stream)
        .map_err(|err| format!("failed to read hello: {err}"))?
    {
        HostMessage::Hello { role } => {
            log::trace!("Connected as role: {:?}", role);
            role
        }
        other => return Err(format!("expected hello, got {other:?}")),
    };
    let view_mode = view_mode_for_role(&role);
    let mut ui = CliUi::new(view_mode).map_err(|err| format!("failed to initialize TUI: {err}"))?;
    ui.set_message(format!("connected as {role:?}"))
        .map_err(|err| format!("failed to draw TUI: {err}"))?;
    write_frame(&mut stream, &ClientMessage::Ready)
        .map_err(|err| format!("failed to send ready: {err}"))?;
    log::trace!("Sent ready message to host");

    if role.is_observer() {
        return run_observer_session(stream, ui);
    }

    let player_id = match role {
        RemoteRole::Player { player_id } => player_id,
        _ => return Err(format!("non-observer CLI role is not a player: {role:?}")),
    };
    run_player_session(stream, ui, view_mode, player_id)
}

fn view_mode_for_role(role: &RemoteRole) -> CliViewMode {
    if role.includes_exact_snapshot_state() {
        CliViewMode::Snapshot
    } else {
        CliViewMode::Normal
    }
}

fn run_player_session(
    mut stream: UnixStream,
    mut ui: CliUi,
    view_mode: CliViewMode,
    player_id: catan_core::gameplay::primitives::player::PlayerId,
) -> Result<(), String> {
    loop {
        let msg = match read_frame::<HostMessage>(&mut stream) {
            Ok(msg) => msg,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                log::error!("Host closed socket unexpectedly");
                return Err(
                    "host closed the CLI socket without a shutdown message; check the host terminal for a panic or startup error"
                        .to_owned(),
                );
            }
            Err(err) => return Err(format!("failed to read host frame: {err}")),
        };
        log::trace!(target: "catan_remote::tui_adapter", "received message from host");
        match msg {
            HostMessage::Hello { .. } => {
                log::trace!("Ignoring duplicate hello message");
            }
            HostMessage::Shutdown { reason } => {
                log::trace!("Shutdown received with reason: {}", reason);
                ui.set_message(format!("shutdown: {reason}"))
                    .map_err(|err| format!("failed to draw TUI: {err}"))?;
                return Ok(());
            }
            HostMessage::SnapshotSaved { path } => {
                ui.set_message(format!("snapshot saved: {path}"))
                    .map_err(|err| format!("failed to draw TUI: {err}"))?;
            }
            HostMessage::SnapshotFailed { reason } => {
                ui.set_message(format!("snapshot failed: {reason}"))
                    .map_err(|err| format!("failed to draw TUI: {err}"))?;
            }
            HostMessage::GameSummary { summary } => {
                let final_view = summary.final_view.as_ref();
                let display = final_summary_view(&summary);
                ui.show_game_summary(&display, final_view)
                    .map_err(|err| format!("failed to draw game summary: {err}"))?;
                return Ok(());
            }
            HostMessage::Event { event, view } => {
                if process_host_event(&mut ui, view_mode, &event, &view, None)? {
                    return Ok(());
                }
            }
            HostMessage::Output {
                output,
                view,
                legal,
            } => match output {
                GameOutput::Event(record) => {
                    if process_host_event(&mut ui, view_mode, &record.event, &view, None)? {
                        return Ok(());
                    }
                }
                GameOutput::DecisionOpened(decision) => {
                    ui.set_active_player(Some(decision.player_id()));
                    if decision.player_id() != player_id {
                        ui.show_model(
                            &view,
                            format!("waiting for player {}", decision.player_id()),
                        )
                        .map_err(|err| format!("failed to draw TUI: {err}"))?;
                        continue;
                    }
                    let Some(request) = decision_request_from_output(&decision, *view, legal)
                    else {
                        let message =
                            format!("unsupported event protocol decision: {:?}", decision.kind());
                        ui.set_message(message)
                            .map_err(|err| format!("failed to draw TUI: {err}"))?;
                        continue;
                    };
                    let response = handle_decision(&mut ui, request)
                        .map_err(|err| format!("failed to handle decision: {err}"))?;
                    let Some(command) = command_from_decision_response(decision.kind(), response)
                    else {
                        let message =
                            format!("unsupported response for decision: {:?}", decision.kind());
                        write_frame(&mut stream, &ClientMessage::Error { message })
                            .map_err(|err| format!("failed to send decision error: {err}"))?;
                        continue;
                    };
                    write_frame(
                        &mut stream,
                        &ClientMessage::SubmitCommand {
                            player_id: decision.player_id(),
                            decision_id: decision.id(),
                            command,
                        },
                    )
                    .map_err(|err| format!("failed to submit command: {err}"))?;
                }
                GameOutput::DecisionClosed { .. } | GameOutput::CommandRejected { .. } => {
                    let message = engine_output_status_message(&output)
                        .expect("status output should have a display message");
                    ui.show_model(&view, message)
                        .map_err(|err| format!("failed to draw TUI: {err}"))?;
                }
            },
            HostMessage::DecisionRequest(request) => {
                if view_mode == CliViewMode::Snapshot {
                    let message = format!(
                        "snapshot observer received unexpected decision request: {request:?}"
                    );
                    log::warn!("{message}");
                    write_frame(&mut stream, &ClientMessage::Error { message })
                        .map_err(|err| format!("failed to send observer error: {err}"))?;
                    continue;
                }
                log::trace!(
                    target: "catan_remote::tui_adapter",
                    "processing decision request id={} kind={}",
                    request.request_id(),
                    request.kind()
                );
                let response = handle_decision(&mut ui, request)
                    .map_err(|err| format!("failed to handle decision: {err}"))?;
                log::trace!("Sending decision response: {:?}", response);
                write_frame(&mut stream, &ClientMessage::DecisionResponse(response))
                    .map_err(|err| format!("failed to send decision response: {err}"))?;
            }
        }
    }
}

fn engine_output_status_message(output: &GameOutput) -> Option<String> {
    match output {
        GameOutput::DecisionClosed { .. } => Some(format!("engine output: {output:?}")),
        GameOutput::CommandRejected { reason, .. } => Some(command_rejection_message(reason)),
        GameOutput::Event(_) | GameOutput::DecisionOpened(_) => None,
    }
}

fn command_rejection_message(reason: &CommandRejectionReason) -> String {
    match reason {
        CommandRejectionReason::IllegalCommand(reason) => {
            format!("invalid command use: {reason}")
        }
        CommandRejectionReason::WrongPlayer { expected } => {
            format!("invalid command use: waiting for p{expected}")
        }
        CommandRejectionReason::WrongPhase => "invalid command use: wrong phase".to_owned(),
        CommandRejectionReason::StaleDecision => "invalid command use: stale decision".to_owned(),
        CommandRejectionReason::GameEnded => "invalid command use: game already ended".to_owned(),
    }
}

fn decision_request_from_output(
    decision: &catan_core::gameplay::game::input::DecisionRequest,
    view: GameProjection,
    legal: crate::protocol::LegalDecisionOptions,
) -> Option<DecisionRequestFrame> {
    let envelope = crate::protocol::DecisionRequestEnvelope {
        request_id: decision.id().0,
        view,
        legal,
    };
    Some(match decision.kind() {
        DecisionKind::InitialSettlement => DecisionRequestFrame::InitialSettlement(envelope),
        DecisionKind::InitialRoad { settlement } => {
            DecisionRequestFrame::InitialRoad(envelope, settlement)
        }
        DecisionKind::InitialPlacement => DecisionRequestFrame::InitStage(envelope),
        DecisionKind::InitCommand => DecisionRequestFrame::InitCommand(envelope),
        DecisionKind::PostDiceCommand => DecisionRequestFrame::PostDice(envelope),
        DecisionKind::PostDevCardCommand => DecisionRequestFrame::PostDevCard(envelope),
        DecisionKind::RegularCommand => DecisionRequestFrame::Regular(envelope),
        DecisionKind::MoveRobber => DecisionRequestFrame::MoveRobber(envelope),
        DecisionKind::ChooseRobbedPlayer { .. } => {
            DecisionRequestFrame::ChoosePlayerToRob(envelope)
        }
        DecisionKind::DiscardHalf { .. } => DecisionRequestFrame::DiscardHalf(envelope),
        DecisionKind::TradeResponse { .. } => DecisionRequestFrame::TradeResponse(envelope),
        DecisionKind::TradeOwnerAction { .. } => DecisionRequestFrame::TradeOwnerAction(envelope),
    })
}

fn command_from_decision_response(
    kind: DecisionKind,
    response: DecisionResponseFrame,
) -> Option<PlayerCommand> {
    match (kind, response) {
        (DecisionKind::InitialSettlement, DecisionResponseFrame::InitialSettlement(pos)) => {
            Some(PlayerCommand::InitialSettlement(pos))
        }
        (DecisionKind::InitialRoad { .. }, DecisionResponseFrame::InitialRoad(path)) => {
            Some(PlayerCommand::InitialRoad(path))
        }
        (DecisionKind::InitialPlacement, DecisionResponseFrame::InitStage(action)) => {
            Some(PlayerCommand::InitialPlacement(action))
        }
        (DecisionKind::InitCommand, DecisionResponseFrame::InitCommand(action)) => {
            Some(PlayerCommand::InitCommand(action))
        }
        (DecisionKind::PostDiceCommand, DecisionResponseFrame::PostDice(action)) => {
            Some(PlayerCommand::PostDice(action))
        }
        (DecisionKind::PostDevCardCommand, DecisionResponseFrame::PostDevCard(action)) => {
            Some(PlayerCommand::PostDevCard(action))
        }
        (DecisionKind::RegularCommand, DecisionResponseFrame::Regular(action)) => {
            Some(PlayerCommand::Regular(action))
        }
        (DecisionKind::MoveRobber, DecisionResponseFrame::MoveRobber(action)) => {
            Some(PlayerCommand::MoveRobber(action))
        }
        (
            DecisionKind::ChooseRobbedPlayer { .. },
            DecisionResponseFrame::ChoosePlayerToRob(action),
        ) => Some(PlayerCommand::ChooseRobbedPlayer(action)),
        (DecisionKind::DiscardHalf { .. }, DecisionResponseFrame::DiscardHalf(action)) => {
            Some(PlayerCommand::DiscardHalf(action))
        }
        (DecisionKind::TradeResponse { .. }, DecisionResponseFrame::AnswerTrade(answer)) => {
            let response = match answer {
                TradeAnswer::Decline => TradeResponseCommand::Reject,
                TradeAnswer::Accept => return None,
            };
            Some(PlayerCommand::Trade(TradeCommand::Respond(response)))
        }
        (DecisionKind::TradeResponse { .. }, DecisionResponseFrame::TradeResponse(response)) => {
            Some(PlayerCommand::Trade(TradeCommand::Respond(response)))
        }
        (
            DecisionKind::TradeOwnerAction { .. },
            DecisionResponseFrame::TradeOwnerAction(command),
        ) => Some(PlayerCommand::Trade(command)),
        _ => None,
    }
}

fn run_observer_session(mut stream: UnixStream, mut ui: CliUi) -> Result<(), String> {
    stream
        .set_nonblocking(true)
        .map_err(|err| format!("failed to set snapshot observer socket nonblocking: {err}"))?;
    let mut reader = NonblockingFrameReader::<HostMessage>::default();
    let mut state = ObserverSessionState {
        latest: SessionViewState::message("connected as observer"),
        event_count: 0,
    };
    loop {
        let mut received_message = false;
        while let Some(msg) = reader
            .poll(&mut stream)
            .map_err(|err| format!("failed to read host frame: {err}"))?
        {
            received_message = true;
            match msg {
                HostMessage::Hello { .. } => {
                    log::trace!("Ignoring duplicate hello message");
                }
                HostMessage::Shutdown { reason } => {
                    return handle_shutdown(&mut ui, reason);
                }
                HostMessage::SnapshotSaved { path } => {
                    state.latest.message = format!("snapshot saved: {path}");
                    draw_latest_or_message(&mut ui, &state.latest, state.event_count)?;
                }
                HostMessage::SnapshotFailed { reason } => {
                    state.latest.message = format!("snapshot failed: {reason}");
                    draw_latest_or_message(&mut ui, &state.latest, state.event_count)?;
                }
                HostMessage::GameSummary { summary } => {
                    let final_view = summary.final_view.as_ref();
                    let display = final_summary_view(&summary);
                    ui.show_game_summary(&display, final_view)
                        .map_err(|err| format!("failed to draw game summary: {err}"))?;
                    return Ok(());
                }
                HostMessage::Event { event, view } => {
                    state.event_count += 1;
                    log::trace!(
                        target: "catan_remote::observer_flow",
                        "decode event_count={} event={:?} {}",
                        state.event_count,
                        event,
                        game_projection_summary(&view)
                    );
                    let view_mode = ui.view_mode();
                    if process_host_event(
                        &mut ui,
                        view_mode,
                        &event,
                        &view,
                        Some(state.event_count),
                    )? {
                        return Ok(());
                    }
                    state.latest = SessionViewState::view(view, ui.current_message());
                }
                HostMessage::Output { output, view, .. } => match output {
                    GameOutput::Event(record) => {
                        state.event_count += 1;
                        let view_mode = ui.view_mode();
                        if process_host_event(
                            &mut ui,
                            view_mode,
                            &record.event,
                            &view,
                            Some(state.event_count),
                        )? {
                            return Ok(());
                        }
                        state.latest = SessionViewState::view(*view, ui.current_message());
                    }
                    other => match other {
                        GameOutput::DecisionOpened(decision) => {
                            ui.set_active_player(Some(decision.player_id()));
                            state.latest = SessionViewState::view(*view, ui.current_message());
                            draw_latest_or_message(&mut ui, &state.latest, state.event_count)?;
                        }
                        GameOutput::DecisionClosed { .. } | GameOutput::CommandRejected { .. } => {
                            let message = engine_output_status_message(&other)
                                .unwrap_or_else(|| ui.current_message());
                            state.latest = SessionViewState::view(*view, message);
                            draw_latest_or_message(&mut ui, &state.latest, state.event_count)?;
                        }
                        GameOutput::Event(_) => unreachable!("event output handled above"),
                    },
                },
                HostMessage::DecisionRequest(request) => {
                    let message =
                        format!("observer received unexpected decision request: {request:?}");
                    send_child_error(&mut stream, message.clone())?;
                    state.latest.message = message;
                    draw_latest_or_message(&mut ui, &state.latest, state.event_count)?;
                }
            }
        }

        let can_save_snapshot = matches!(ui.view_mode(), CliViewMode::Snapshot);
        handle_control_input(
            &mut ui,
            &mut stream,
            &mut state.latest,
            can_save_snapshot,
            state.event_count,
        )?;

        if !received_message {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

struct ObserverSessionState {
    latest: SessionViewState,
    event_count: u64,
}

struct SessionViewState {
    view: Option<GameProjection>,
    message: String,
}

impl SessionViewState {
    fn message(message: impl Into<String>) -> Self {
        Self {
            view: None,
            message: message.into(),
        }
    }

    fn view(view: GameProjection, message: impl Into<String>) -> Self {
        Self {
            view: Some(view),
            message: message.into(),
        }
    }
}

fn process_host_event(
    ui: &mut CliUi,
    _view_mode: CliViewMode,
    event: &catan_core::gameplay::game::event::GameEvent,
    view: &GameProjection,
    observer_event_count: Option<u64>,
) -> Result<bool, String> {
    log::trace!(
        target: "catan_remote::tui_adapter",
        "processing event: {:?}",
        event
    );
    let event_message = ui.record_game_event(event, view);

    let message = event_message.unwrap_or_else(|| ui.current_message());
    match observer_event_count {
        Some(event_count) => {
            log::trace!(
                    target: "catan_remote::observer_flow",
                    "display event_count={} event={:?} {}",
                    event_count,
                    event,
            game_projection_summary(view)
                );
            ui.show_observer_model(view, message, event_count)
        }
        None => ui.show_model(view, message),
    }
    .map_err(|err| format!("failed to draw TUI: {err}"))?;
    Ok(false)
}

fn final_summary_view(summary: &catan_runtime::run_stats::GameSummary) -> FinalGameSummaryView {
    FinalGameSummaryView {
        result: summary
            .result
            .as_ref()
            .map(|result| format!("{result:?}"))
            .unwrap_or_else(|| "unknown".to_owned()),
        turns_started: summary.run.turns_started,
        player_rankings: summary
            .final_view
            .as_ref()
            .map(final_player_rankings)
            .unwrap_or_default(),
        dice_counts: catan_core::math::dice::DiceRoll::iter()
            .map(|roll| (roll.get(), summary.dice.count(roll)))
            .collect(),
        resources_distributed: summary.resources.distributed.total(),
        resources_discarded: summary.resources.discarded.total(),
        resources_stolen: summary.resources.stolen.total(),
        roads_built: summary.builds.roads,
        settlements_built: summary.builds.settlements,
        cities_built: summary.builds.cities,
        knights_used: summary.dev_cards_used.knight,
        year_of_plenty_used: summary.dev_cards_used.year_of_plenty,
        road_build_used: summary.dev_cards_used.road_build,
        monopoly_used: summary.dev_cards_used.monopoly,
    }
}

fn final_player_rankings(view: &GameProjection) -> Vec<FinalPlayerSummaryView> {
    let mut rows = view
        .public
        .players
        .iter()
        .map(|player| {
            let builds = view
                .public
                .builds
                .iter()
                .find(|builds| builds.player_id == player.player_id);
            let build_vp = builds
                .map(|builds| {
                    builds
                        .establishments
                        .iter()
                        .map(|establishment| match establishment.stage {
                            catan_core::gameplay::primitives::build::EstablishmentType::Settlement => {
                                catan_core::constants::vp::SETTLEMENT_VP
                            }
                            catan_core::gameplay::primitives::build::EstablishmentType::City => {
                                catan_core::constants::vp::CITY_VP
                            }
                        })
                        .sum::<u16>()
                })
                .unwrap_or(0);
            let dev_card_vp = view
                .omniscient
                .as_ref()
                .and_then(|omniscient| {
                    omniscient
                        .players
                        .iter()
                        .find(|private| private.player_id == player.player_id)
                })
                .map(|private| private.dev_cards.victory_pts)
                .or(player.victory_points)
                .unwrap_or(0);
            let longest_road_vp =
                (view.public.longest_road_owner == Some(player.player_id)) as u16
                    * catan_core::constants::vp::LONGEST_ROAD_VP;
            let largest_army_vp =
                (view.public.largest_army_owner == Some(player.player_id)) as u16
                    * catan_core::constants::vp::LARGEST_ARMY_VP;
            let resources = view
                .omniscient
                .as_ref()
                .and_then(|omniscient| {
                    omniscient
                        .players
                        .iter()
                        .find(|private| private.player_id == player.player_id)
                })
                .map(|private| private.resources.total())
                .unwrap_or_else(|| match player.resources {
                    catan_core::gameplay::game::projection::PublicPlayerResourcesProjection::Exact(resources) => {
                        resources.total()
                    }
                    catan_core::gameplay::game::projection::PublicPlayerResourcesProjection::Total(total) => {
                        total
                    }
                });
            let roads = builds.map(|builds| builds.roads.len() as u16).unwrap_or(0);
            let army = player.played_dev_cards.knight;

            FinalPlayerSummaryView {
                rank: 0,
                player_id: player.player_id,
                total_vp: build_vp + dev_card_vp + longest_road_vp + largest_army_vp,
                build_vp,
                dev_card_vp,
                longest_road_vp,
                largest_army_vp,
                resources,
                roads,
                army,
                longest_road_len: player.longest_road_length,
            }
        })
        .collect::<Vec<_>>();

    rows.sort_by(|a, b| {
        b.total_vp
            .cmp(&a.total_vp)
            .then_with(|| b.build_vp.cmp(&a.build_vp))
            .then_with(|| b.longest_road_len.cmp(&a.longest_road_len))
            .then_with(|| a.player_id.cmp(&b.player_id))
    });
    for (idx, row) in rows.iter_mut().enumerate() {
        row.rank = idx + 1;
    }
    rows
}

fn handle_control_input(
    ui: &mut CliUi,
    stream: &mut UnixStream,
    latest: &mut SessionViewState,
    can_save_snapshot: bool,
    event_count: u64,
) -> Result<(), String> {
    match ui
        .poll_control_input()
        .map_err(|err| format!("failed to read control input: {err}"))?
    {
        Some(ControlInput::SaveSnapshot) if can_save_snapshot => {
            write_frame(stream, &ClientMessage::SaveSnapshot)
                .map_err(|err| format!("failed to request snapshot: {err}"))?;
            latest.message = "snapshot requested".to_owned();
            draw_latest_or_message(ui, latest, event_count)
        }
        Some(ControlInput::SaveSnapshot) => Ok(()),
        Some(ControlInput::Redraw) => draw_latest_or_message(ui, latest, event_count),
        None => Ok(()),
    }
}

fn draw_latest_or_message(
    ui: &mut CliUi,
    latest: &SessionViewState,
    event_count: u64,
) -> Result<(), String> {
    match latest.view.as_ref() {
        Some(view) => ui
            .show_observer_model(view, latest.message.clone(), event_count)
            .map_err(|err| format!("failed to draw TUI: {err}")),
        None => ui
            .set_message(latest.message.clone())
            .map_err(|err| format!("failed to draw TUI: {err}")),
    }
}

fn handle_shutdown(ui: &mut CliUi, reason: String) -> Result<(), String> {
    log::trace!("Shutdown received with reason: {}", reason);
    ui.set_message(format!("shutdown: {reason}"))
        .map_err(|err| format!("failed to draw TUI: {err}"))?;
    Ok(())
}

fn send_child_error(stream: &mut UnixStream, message: String) -> Result<(), String> {
    log::warn!("{message}");
    write_frame(stream, &ClientMessage::Error { message })
        .map_err(|err| format!("failed to send observer error: {err}"))
}

fn handle_decision(
    ui: &mut CliUi,
    request: DecisionRequestFrame,
) -> io::Result<DecisionResponseFrame> {
    log::trace!(
        target: "catan_remote::tui_adapter",
        "handling decision request id={} kind={}",
        request.request_id(),
        request.kind()
    );
    match request {
        DecisionRequestFrame::InitialSettlement(envelope) => {
            Ok(DecisionResponseFrame::InitialSettlement(
                read_initial_settlement(ui, &envelope, "settlement: ")?,
            ))
        }
        DecisionRequestFrame::InitialRoad(envelope, settlement) => {
            Ok(DecisionResponseFrame::InitialRoad(
                read_initial_road(ui, &envelope, settlement, "road: ")?.path,
            ))
        }
        DecisionRequestFrame::InitStage(envelope) => loop {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing InitStage decision id={}",
                envelope.request_id
            );
            let settlement = read_initial_settlement(ui, &envelope, "settlement: ")?;
            log::trace!("Selected settlement: {:?}", settlement);
            let road = read_initial_road(ui, &envelope, settlement, "road: ")?;
            log::trace!("Selected road: {:?}", road);
            if let Some(action) = InitialPlacementCommand::try_new(settlement, road.path) {
                break Ok(DecisionResponseFrame::InitStage(action));
            }

            log::warn!(
                target: "catan_remote::tui_adapter",
                "incorrect InitStage decision id={}",
                envelope.request_id
            );
        },
        DecisionRequestFrame::InitCommand(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing InitCommand decision id={}",
                envelope.request_id
            );
            let action = read_init_action(ui, &envelope)?;
            log::trace!("Init action result: {:?}", action);
            Ok(DecisionResponseFrame::InitCommand(action))
        }
        DecisionRequestFrame::PostDice(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing PostDice decision id={}",
                envelope.request_id
            );
            let action = read_post_dice_action(ui, &envelope)?;
            log::trace!("Post-dice action result: {:?}", action);
            Ok(DecisionResponseFrame::PostDice(action))
        }
        DecisionRequestFrame::PostDevCard(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing PostDevCard decision id={} (automatically rolling dice)",
                envelope.request_id
            );
            ui.show_model(&envelope.view, "dev card resolved; rolling dice".to_owned())?;
            Ok(DecisionResponseFrame::PostDevCard(
                PostDevCardCommand::RollDice,
            ))
        }
        DecisionRequestFrame::Regular(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing Regular decision id={}",
                envelope.request_id
            );
            let action = read_regular_action(ui, &envelope)?;
            log::trace!("Regular action result: {:?}", action);
            Ok(DecisionResponseFrame::Regular(action))
        }
        DecisionRequestFrame::MoveRobber(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing MoveRobber decision id={}",
                envelope.request_id
            );
            let hex = read_hex(ui, &envelope, "robber hex: ")?;
            log::trace!("Selected robber hex: {:?}", hex);
            Ok(DecisionResponseFrame::MoveRobber(MoveRobberCommand(hex)))
        }
        DecisionRequestFrame::ChoosePlayerToRob(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing ChoosePlayerToRob decision id={} robber_pos={:?}",
                envelope.request_id,
                envelope.legal.robber_pos
            );
            let player_id = read_robbed_player(ui, &envelope, "robbed player: ")?;
            log::trace!("Selected player to rob: {}", player_id);
            Ok(DecisionResponseFrame::ChoosePlayerToRob(
                ChooseRobbedPlayerCommand(player_id),
            ))
        }
        DecisionRequestFrame::AnswerTrade(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing AnswerTrade decision id={}",
                envelope.request_id
            );
            let answer = ui.prompt(&envelope.view, "answer trade [y/N]: ")?;
            let answer = match answer.as_str() {
                "y" | "yes" => {
                    log::trace!("Trade accepted");
                    TradeAnswer::Accept
                }
                _ => {
                    log::trace!("Trade declined");
                    TradeAnswer::Decline
                }
            };
            Ok(DecisionResponseFrame::AnswerTrade(answer))
        }
        DecisionRequestFrame::TradeResponse(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing TradeResponse decision id={}",
                envelope.request_id
            );
            let session = envelope
                .view
                .public
                .trade_sessions
                .last()
                .map(|session| session.id)
                .unwrap_or(catan_core::gameplay::game::trade::TradeSessionId(0));
            let response = read_trade_response_action(ui, &envelope.view, session)?;
            Ok(DecisionResponseFrame::TradeResponse(response))
        }
        DecisionRequestFrame::TradeOwnerAction(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing TradeOwnerAction decision id={}",
                envelope.request_id
            );
            let session = envelope
                .view
                .public
                .trade_sessions
                .last()
                .map(|session| session.id)
                .unwrap_or(catan_core::gameplay::game::trade::TradeSessionId(0));
            let command = read_trade_owner_action(ui, &envelope.view, session)?;
            Ok(DecisionResponseFrame::TradeOwnerAction(command))
        }
        DecisionRequestFrame::DiscardHalf(envelope) => {
            log::trace!(
                target: "catan_remote::tui_adapter",
                "processing DiscardHalf decision id={}",
                envelope.request_id
            );
            let resources = loop {
                if let Some(resources) = ui.select_discard_cards(&envelope.view)? {
                    break resources;
                }
            };
            log::trace!("Resources to discard: {:?}", resources);
            Ok(DecisionResponseFrame::DiscardHalf(DiscardHalfCommand(
                resources,
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::protocol::{DecisionResponseFrame, GameProjection, LegalDecisionOptions};
    use catan_core::{
        gameplay::game::command::RegularCommand,
        gameplay::game::{
            decision::{DecisionId, DecisionKind, DecisionLifetime, OpenDecision},
            input::{PlayerCommand, TradeCommand, TradeResponseCommand},
            trade::{TradeOfferId, TradeSessionId},
            view::{ContextFactory, VisibilityConfig},
        },
        gameplay::primitives::player::PlayerId,
    };

    use super::{command_from_decision_response, decision_request_from_output};

    const P0: PlayerId = PlayerId::new(0);

    fn test_model() -> GameProjection {
        let init = catan_core::gameplay::game::state::SetupGameState::default();
        let state = init.finish();
        let index = catan_core::gameplay::game::index::GameIndex::rebuild(&state);
        let visibility = VisibilityConfig::default();
        let factory = ContextFactory {
            state: &state,
            index: &index,
            visibility: &visibility,
            domestic_trade_enabled: true,
            trade_sessions: &[],
        };
        GameProjection::from_decision(&factory.player_decision_context(0, None))
    }

    #[test]
    fn event_decision_regular_response_maps_to_submit_command_payload() {
        let decision = OpenDecision {
            id: DecisionId(9),
            player_id: P0,
            kind: DecisionKind::RegularCommand,
            lifetime: DecisionLifetime::OneShot,
        };

        let decision_request =
            catan_core::gameplay::game::input::DecisionRequest::from_open_decision(&decision);
        let request = decision_request_from_output(
            &decision_request,
            test_model(),
            LegalDecisionOptions::default(),
        )
        .expect("regular decision should map to a request");
        assert_eq!(request.request_id(), 9);

        let command = command_from_decision_response(
            decision.kind,
            DecisionResponseFrame::Regular(RegularCommand::EndMove),
        );
        assert!(matches!(
            command,
            Some(PlayerCommand::Regular(RegularCommand::EndMove))
        ));
    }

    #[test]
    fn event_decision_trade_response_maps_to_submit_command_payload() {
        let command = command_from_decision_response(
            DecisionKind::TradeResponse {
                session: TradeSessionId(3),
            },
            DecisionResponseFrame::TradeResponse(TradeResponseCommand::Accept {
                offer_id: TradeOfferId(1),
            }),
        );

        assert!(matches!(
            command,
            Some(PlayerCommand::Trade(TradeCommand::Respond(
                TradeResponseCommand::Accept { offer_id }
            ))) if offer_id == TradeOfferId(1)
        ));
    }

    #[test]
    fn event_decision_trade_owner_maps_to_submit_command_payload() {
        let command = command_from_decision_response(
            DecisionKind::TradeOwnerAction {
                session: TradeSessionId(3),
            },
            DecisionResponseFrame::TradeOwnerAction(TradeCommand::Commit {
                offer_id: TradeOfferId(2),
            }),
        );

        assert!(matches!(
            command,
            Some(PlayerCommand::Trade(TradeCommand::Commit { offer_id }))
                if offer_id == TradeOfferId(2)
        ));
    }

    #[test]
    fn player_engine_status_outputs_keep_the_current_model_visible() {
        let output = catan_core::gameplay::game::output::GameOutput::DecisionClosed {
            decision_id: DecisionId(3),
        };

        let message = super::engine_output_status_message(&output);

        assert!(message.is_some());
    }

    #[test]
    fn command_rejections_are_status_messages() {
        let output = catan_core::gameplay::game::output::GameOutput::CommandRejected {
            token: catan_core::gameplay::game::input::DecisionToken {
                id: DecisionId(3),
                player_id: P0,
            },
            reason: catan_core::gameplay::game::output::CommandRejectionReason::IllegalCommand(
                "not enough resources to buy development card".to_owned(),
            ),
        };

        assert_eq!(
            super::engine_output_status_message(&output).as_deref(),
            Some("invalid command use: not enough resources to buy development card")
        );
    }
}
