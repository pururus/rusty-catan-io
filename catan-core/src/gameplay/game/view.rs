use crate::common::SmallSet;
use smallvec::SmallVec;

use crate::{
    algorithm,
    gameplay::{
        constants::capacities::{PLAYER_PORTS_INLINE, PLAYER_VIEW_INLINE},
        field::state::{BoardLayout, BoardState},
        game::trade::TradeSession,
        game::{index::GameIndex, query::GameQuery, state::TableState},
        primitives::{
            PortKind,
            bank::{Bank, DeckFullnessLevel},
            build::BoardBuildData,
            dev_card::{DevCardData, UsableDevCardSet},
            player::PlayerId,
            resource::{ResourceMap, ResourceSet},
        },
    },
    topology::Hex,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountingMode {
    Human,
    Counting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayerVisibility {
    pub id: PlayerId,
    pub counting: CountingMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpectatorVisibility {
    pub counting: CountingMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibilityPolicy {
    Player(PlayerVisibility),
    Spectator(SpectatorVisibility),
    Omniscient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibilityConfig {
    pub player_mode: CountingMode,
    pub spectator_mode: CountingMode,
}

impl Default for VisibilityConfig {
    fn default() -> Self {
        Self {
            player_mode: CountingMode::Human,
            spectator_mode: CountingMode::Human,
        }
    }
}

impl VisibilityConfig {
    pub fn player_policy(&self, id: impl Into<PlayerId>) -> VisibilityPolicy {
        let id = id.into();
        VisibilityPolicy::Player(PlayerVisibility {
            id,
            counting: self.player_mode,
        })
    }

    pub fn spectator_policy(&self) -> VisibilityPolicy {
        VisibilityPolicy::Spectator(SpectatorVisibility {
            counting: self.spectator_mode,
        })
    }
}

#[derive(Debug, Clone)]
pub enum PublicBankResources {
    Exact(ResourceSet),
    Approx(ResourceMap<DeckFullnessLevel>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicBankDevCards {
    Exact(u16),
    Approx(DeckFullnessLevel),
}

impl PublicBankDevCards {
    pub fn has_cards(&self) -> bool {
        match self {
            Self::Exact(count) => *count > 0,
            Self::Approx(level) => *level != DeckFullnessLevel::Empty,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PublicBankView {
    pub resources: PublicBankResources,
    pub dev_cards: PublicBankDevCards,
}

#[cfg(test)]
mod tests {
    use super::{
        ContextFactory, CountingMode, PublicBankDevCards, PublicBankResources, VisibilityConfig,
        VisibilityPolicy,
    };
    use crate::gameplay::{
        game::{index::GameIndex, state::SetupGameState},
        primitives::{bank::DeckFullnessLevel, dev_card::DevCardKind},
    };

    #[test]
    fn human_public_bank_projects_dev_deck_as_fullness_level() {
        let mut state = SetupGameState::default().finish();
        state.bank.dev_cards = vec![DevCardKind::VictoryPoint; 7];
        let index = GameIndex::rebuild(&state);
        let visibility = VisibilityConfig::default();
        let factory = ContextFactory {
            state: &state,
            index: &index,
            visibility: &visibility,
            domestic_trade_enabled: true,
            trade_sessions: &[],
        };

        let public = factory.spectator_public_view();

        assert_eq!(
            public.bank.dev_cards,
            PublicBankDevCards::Approx(DeckFullnessLevel::Low)
        );
    }

    #[test]
    fn counting_public_bank_projects_exact_dev_deck_count() {
        let mut state = SetupGameState::default().finish();
        state.bank.dev_cards.truncate(13);
        let index = GameIndex::rebuild(&state);
        let visibility = VisibilityConfig {
            player_mode: CountingMode::Counting,
            spectator_mode: CountingMode::Counting,
        };
        let factory = ContextFactory {
            state: &state,
            index: &index,
            visibility: &visibility,
            domestic_trade_enabled: true,
            trade_sessions: &[],
        };

        let public = factory.public_view(VisibilityPolicy::Omniscient);

        assert_eq!(public.bank.dev_cards, PublicBankDevCards::Exact(13));
        assert!(matches!(
            public.bank.resources,
            PublicBankResources::Exact(_)
        ));
    }
}

#[derive(Debug, Clone)]
pub enum PublicPlayerResources {
    Exact(ResourceSet),
    Total(u16),
}

impl Default for PublicPlayerResources {
    fn default() -> Self {
        Self::Total(0)
    }
}

#[derive(Debug, Clone, Default)]
pub enum PublicVpKnowledge {
    #[default]
    Hidden,
    Exact(u16),
}

#[derive(Debug, Clone, Default)]
pub struct PublicPlayerDevCards {
    pub queued: u16,
    pub active: u16,
    pub played: UsableDevCardSet,
    pub victory_points: PublicVpKnowledge,
}

#[derive(Debug, Clone, Default)]
pub struct PublicPlayerView {
    pub player_id: PlayerId,
    pub resources: PublicPlayerResources,
    pub dev_cards: PublicPlayerDevCards,
    pub longest_road_length: u16,
}

type PublicPlayerViews = SmallVec<[PublicPlayerView; PLAYER_VIEW_INLINE]>;

#[derive(Debug, Clone)]
pub struct PublicGameView<'a> {
    pub domestic_trade_enabled: bool,
    pub board: &'a BoardLayout,
    pub board_state: &'a BoardState,
    pub bank: PublicBankView,
    pub players: PublicPlayerViews,
    pub builds: &'a BoardBuildData,
    pub index: &'a GameIndex,
    pub trade_sessions: &'a [TradeSession],
    pub longest_road_owner: Option<PlayerId>,
    pub largest_army_owner: Option<PlayerId>,
    ports_acquired: &'a [SmallSet<PortKind, PLAYER_PORTS_INLINE>],
}

#[derive(Debug, Clone, Copy)]
pub struct PrivatePlayerView<'a> {
    pub player_id: PlayerId,
    pub resources: &'a ResourceSet,
    pub dev_cards: &'a DevCardData,
}

#[derive(Debug, Clone, Copy)]
pub struct OmniscientGameView<'a> {
    pub state: &'a TableState,
    pub index: &'a GameIndex,
}

#[derive(Debug, Clone, Copy)]
pub struct SearchFactory<'a> {
    state: &'a TableState,
    policy: VisibilityPolicy,
    root_player: PlayerId,
}

#[derive(Debug, Clone)]
pub struct SearchSeed {
    pub root_player: PlayerId,
    pub policy: VisibilityPolicy,
    pub state: TableState,
}

#[derive(Debug, Clone)]
pub struct PlayerDecisionContext<'a> {
    pub actor: PlayerId,
    pub public: PublicGameView<'a>,
    pub private: PrivatePlayerView<'a>,
    pub search: Option<SearchFactory<'a>>,
}

impl PlayerDecisionContext<'_> {
    pub fn counting(&self) -> CountingMode {
        match &self.public.players[0].resources {
            PublicPlayerResources::Exact(_) => CountingMode::Counting,
            PublicPlayerResources::Total(_) => CountingMode::Human,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlayerNotificationContext<'a> {
    pub self_id: PlayerId,
    pub public: PublicGameView<'a>,
    pub private: PrivatePlayerView<'a>,
}

pub struct ContextFactory<'a> {
    pub domestic_trade_enabled: bool,
    pub state: &'a TableState,
    pub index: &'a GameIndex,
    pub visibility: &'a VisibilityConfig,
    pub trade_sessions: &'a [TradeSession],
}

impl<'a> PublicGameView<'a> {
    pub fn is_player_on_hex(&self, id: PlayerId, hex: Hex) -> bool {
        algorithm::is_player_on_hex(hex, self.builds.by_player(id))
    }

    pub fn players_on_hex(&self, hex: Hex) -> impl Iterator<Item = PlayerId> + use<'_> {
        algorithm::players_on_hex(hex, self.builds.players().iter())
    }

    pub fn get_ports_acquired(&self) -> Vec<SmallSet<PortKind, PLAYER_PORTS_INLINE>> {
        algorithm::get_ports_acquired(self.board.ports_intersection(), self.builds)
    }

    pub fn ports_acquired_for(
        &self,
        player_id: PlayerId,
    ) -> &'a SmallSet<PortKind, PLAYER_PORTS_INLINE> {
        &self.ports_acquired[player_id.index()]
    }

    pub fn legal_road_candidates_for(
        &self,
        player_id: PlayerId,
    ) -> &crate::gameplay::primitives::build::PathSet {
        &self.index.legal_road_candidates[player_id.index()]
    }

    pub fn has_establishment_in_deadzone(&self, pos: crate::topology::Intersection) -> bool {
        self.index.deadzone_intersections.contains(&pos)
    }
}

impl<'a> SearchFactory<'a> {
    pub fn new(
        state: &'a TableState,
        policy: VisibilityPolicy,
        root_player: impl Into<PlayerId>,
    ) -> Self {
        let root_player = root_player.into();
        Self {
            state,
            policy,
            root_player,
        }
    }

    pub fn make_owned(&self) -> SearchSeed {
        SearchSeed {
            root_player: self.root_player,
            policy: self.policy,
            state: self.state.clone(),
        }
    }

    pub fn state(&self) -> &'a TableState {
        self.state
    }
}

impl<'a> ContextFactory<'a> {
    pub fn player_decision_context(
        &self,
        player_id: impl Into<PlayerId>,
        search: Option<SearchFactory<'a>>,
    ) -> PlayerDecisionContext<'a> {
        let player_id = player_id.into();
        PlayerDecisionContext {
            actor: player_id,
            public: self.public_view(self.visibility.player_policy(player_id)),
            private: self.private_view(player_id),
            search,
        }
    }

    pub fn player_notification_context(
        &self,
        player_id: PlayerId,
    ) -> PlayerNotificationContext<'a> {
        PlayerNotificationContext {
            self_id: player_id,
            public: self.public_view(self.visibility.player_policy(player_id)),
            private: self.private_view(player_id),
        }
    }

    pub fn spectator_public_view(&self) -> PublicGameView<'a> {
        self.public_view(self.visibility.spectator_policy())
    }

    pub fn omniscient_view(&self) -> OmniscientGameView<'a> {
        OmniscientGameView {
            state: self.state,
            index: self.index,
        }
    }

    pub fn public_view(&self, policy: VisibilityPolicy) -> PublicGameView<'a> {
        let query = GameQuery::new(self.state, self.index);

        PublicGameView {
            domestic_trade_enabled: self.domestic_trade_enabled,
            board: &self.state.board,
            board_state: &self.state.board_state,
            bank: self.project_bank(policy),
            players: self.project_players(policy),
            builds: &self.state.builds,
            index: self.index,
            trade_sessions: self.trade_sessions,
            longest_road_owner: query.longest_road_owner(),
            largest_army_owner: query.largest_army_owner(),
            ports_acquired: &self.index.ports_acquired,
        }
    }

    pub fn private_view(&self, player_id: PlayerId) -> PrivatePlayerView<'a> {
        let p = self.state.players.get(player_id);
        PrivatePlayerView {
            player_id,
            resources: p.resources(),
            dev_cards: p.dev_cards(),
        }
    }

    fn project_bank(&self, policy: VisibilityPolicy) -> PublicBankView {
        PublicBankView {
            resources: project_bank_resources(&self.state.bank, policy),
            dev_cards: project_bank_dev_cards(&self.state.bank, policy),
        }
    }

    fn project_players(&self, policy: VisibilityPolicy) -> PublicPlayerViews {
        self.state
            .players
            .iter()
            .enumerate()
            .map(|(player_id, player)| {
                let player_id =
                    PlayerId::try_from(player_id).expect("player count should fit in u8");
                project_player(
                    player_id,
                    player.resources(),
                    player.dev_cards(),
                    self.index.longest_road_lengths[player_id.index()],
                    policy,
                )
            })
            .collect()
    }
}

fn project_bank_resources(bank: &Bank, policy: VisibilityPolicy) -> PublicBankResources {
    match policy {
        VisibilityPolicy::Player(PlayerVisibility {
            counting: CountingMode::Counting,
            ..
        })
        | VisibilityPolicy::Spectator(SpectatorVisibility {
            counting: CountingMode::Counting,
        })
        | VisibilityPolicy::Omniscient => PublicBankResources::Exact(bank.resources),
        VisibilityPolicy::Player(PlayerVisibility {
            counting: CountingMode::Human,
            ..
        })
        | VisibilityPolicy::Spectator(SpectatorVisibility {
            counting: CountingMode::Human,
        }) => PublicBankResources::Approx(public_bank_resource_levels(bank)),
    }
}

fn public_bank_resource_levels(bank: &Bank) -> ResourceMap<DeckFullnessLevel> {
    ResourceMap {
        brick: DeckFullnessLevel::new_or_panic(bank.resources.brick),
        wood: DeckFullnessLevel::new_or_panic(bank.resources.wood),
        wheat: DeckFullnessLevel::new_or_panic(bank.resources.wheat),
        sheep: DeckFullnessLevel::new_or_panic(bank.resources.sheep),
        ore: DeckFullnessLevel::new_or_panic(bank.resources.ore),
    }
}

fn project_bank_dev_cards(bank: &Bank, policy: VisibilityPolicy) -> PublicBankDevCards {
    let count = bank.dev_cards.len() as u16;
    match policy {
        VisibilityPolicy::Player(PlayerVisibility {
            counting: CountingMode::Counting,
            ..
        })
        | VisibilityPolicy::Spectator(SpectatorVisibility {
            counting: CountingMode::Counting,
        })
        | VisibilityPolicy::Omniscient => PublicBankDevCards::Exact(count),
        VisibilityPolicy::Player(PlayerVisibility {
            counting: CountingMode::Human,
            ..
        })
        | VisibilityPolicy::Spectator(SpectatorVisibility {
            counting: CountingMode::Human,
        }) => PublicBankDevCards::Approx(DeckFullnessLevel::dev_card_deck(count)),
    }
}

fn project_player(
    player_id: PlayerId,
    resources: &ResourceSet,
    dev_cards: &DevCardData,
    longest_road_length: u16,
    policy: VisibilityPolicy,
) -> PublicPlayerView {
    let resources = match policy {
        VisibilityPolicy::Player(PlayerVisibility {
            counting: CountingMode::Counting,
            ..
        })
        | VisibilityPolicy::Spectator(SpectatorVisibility {
            counting: CountingMode::Counting,
        })
        | VisibilityPolicy::Omniscient => PublicPlayerResources::Exact(*resources),
        VisibilityPolicy::Player(_) | VisibilityPolicy::Spectator(_) => {
            PublicPlayerResources::Total(resources.total())
        }
    };

    let victory_points = match policy {
        VisibilityPolicy::Omniscient => PublicVpKnowledge::Exact(dev_cards.victory_pts),
        VisibilityPolicy::Player(_) | VisibilityPolicy::Spectator(_) => PublicVpKnowledge::Hidden,
    };

    PublicPlayerView {
        player_id,
        resources,
        longest_road_length,
        dev_cards: PublicPlayerDevCards {
            queued: dev_cards.queued.total(),
            active: dev_cards.active.total(),
            played: dev_cards.used,
            victory_points,
        },
    }
}
