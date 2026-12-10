use catan_core::gameplay::primitives::{
    player::PlayerId,
    resource::Resource,
    trade::{BankTrade, BankTradeKind},
};
use serde::{Deserialize, Serialize};

use crate::{
    catanatron::{RESOURCES, resource_id},
    graph_policy::session::SEAT_COUNT,
};

pub const ACTION_VERSION: u32 = 1;
pub const NODE_COUNT: usize = 54;
pub const EDGE_COUNT: usize = 72;
pub const HEX_COUNT: usize = 19;

const RES_COUNT: u32 = RESOURCES.len() as u32;
const VICTIM_SLOTS: u32 = SEAT_COUNT as u32 + 1;
const BANK_PAIRS: u32 = RES_COUNT * (RES_COUNT - 1);
const EDGE_PAIRS: u32 = EDGE_COUNT as u32 * (EDGE_COUNT as u32 - 1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionHead {
    Turn,
    Discard,
    Settlement,
    Road,
    City,
    Robber,
    Knight,
    BankTrade,
    Monopoly,
    YearOfPlenty,
    YearOfPlentyOne,
    RoadBuildSkip,
    RoadBuildOne,
    RoadBuildPair,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionHeadRange {
    pub head: ActionHead,
    pub start: u32,
    pub len: u32,
}

impl ActionHeadRange {
    pub const fn end(self) -> u32 {
        self.start + self.len
    }
}

const HEAD_WIDTHS: [(ActionHead, u32); 14] = [
    (ActionHead::Turn, 3),
    (ActionHead::Discard, RES_COUNT),
    (ActionHead::Settlement, NODE_COUNT as u32),
    (ActionHead::Road, EDGE_COUNT as u32),
    (ActionHead::City, NODE_COUNT as u32),
    (ActionHead::Robber, HEX_COUNT as u32 * VICTIM_SLOTS),
    (ActionHead::Knight, HEX_COUNT as u32 * VICTIM_SLOTS),
    (ActionHead::BankTrade, 3 * BANK_PAIRS),
    (ActionHead::Monopoly, RES_COUNT),
    (ActionHead::YearOfPlenty, RES_COUNT * (RES_COUNT + 1) / 2),
    (ActionHead::YearOfPlentyOne, RES_COUNT),
    (ActionHead::RoadBuildSkip, 1),
    (ActionHead::RoadBuildOne, EDGE_COUNT as u32),
    (ActionHead::RoadBuildPair, EDGE_PAIRS),
];

const fn action_heads() -> [ActionHeadRange; HEAD_WIDTHS.len()] {
    let mut result = [ActionHeadRange {
        head: ActionHead::Turn,
        start: 0,
        len: 0,
    }; HEAD_WIDTHS.len()];
    let mut start = 0;
    let mut index = 0;
    while index < HEAD_WIDTHS.len() {
        let (head, len) = HEAD_WIDTHS[index];
        result[index] = ActionHeadRange { head, start, len };
        index += 1;
        start += len;
    }
    result
}

pub const ACTION_HEADS: [ActionHeadRange; HEAD_WIDTHS.len()] = action_heads();
pub const ACTION_COUNT: u32 = ACTION_HEADS[ACTION_HEADS.len() - 1].end();

impl ActionHead {
    pub const fn range(self) -> ActionHeadRange {
        ACTION_HEADS[self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    RollDice,
    EndTurn,
    BuyDevCard,
    Discard(Resource),
    Settlement(u8),
    Road(u8),
    City(u8),
    Robber { hex: u8, victim: Option<PlayerId> },
    Knight { hex: u8, victim: Option<PlayerId> },
    BankTrade(BankTrade),
    Monopoly(Resource),
    YearOfPlenty(Resource, Resource),
    YearOfPlentyOne(Resource),
    RoadBuildSkip,
    RoadBuildOne(u8),
    RoadBuildPair(u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionCodecError {
    OutOfRange(u32),
    InvalidAction(Action),
}

impl Action {
    pub fn encode(self) -> Result<u32, ActionCodecError> {
        use ActionHead as H;
        let (head, offset) = match self {
            Self::RollDice => (H::Turn, 0),
            Self::EndTurn => (H::Turn, 1),
            Self::BuyDevCard => (H::Turn, 2),
            Self::Discard(resource) => (H::Discard, resource_id(resource) as u32),
            Self::Settlement(node) => (H::Settlement, u32::from(node)),
            Self::Road(edge) => (H::Road, u32::from(edge)),
            Self::City(node) => (H::City, u32::from(node)),
            Self::Robber { hex, victim } => (H::Robber, self.robber_offset(hex, victim)?),
            Self::Knight { hex, victim } => (H::Knight, self.robber_offset(hex, victim)?),
            Self::BankTrade(trade) => {
                let kind = match trade.kind {
                    BankTradeKind::BankGeneric => 0,
                    BankTradeKind::PortGeneric => 1,
                    BankTradeKind::PortSpecific => 2,
                };
                let give = resource_id(trade.give) as u32;
                let take = resource_id(trade.take) as u32;
                let pair = distinct_pair_id(give, take, RES_COUNT)
                    .ok_or(ActionCodecError::InvalidAction(self))?;
                (H::BankTrade, kind * BANK_PAIRS + pair)
            }
            Self::Monopoly(resource) => (H::Monopoly, resource_id(resource) as u32),
            Self::YearOfPlenty(first, second) => {
                let first = resource_id(first) as u32;
                let second = resource_id(second) as u32;
                if first > second {
                    return Err(ActionCodecError::InvalidAction(self));
                }
                let prefix: u32 = (0..first).map(|row| RES_COUNT - row).sum();
                (H::YearOfPlenty, prefix + second - first)
            }
            Self::YearOfPlentyOne(resource) => (H::YearOfPlentyOne, resource_id(resource) as u32),
            Self::RoadBuildSkip => (H::RoadBuildSkip, 0),
            Self::RoadBuildOne(edge) => (H::RoadBuildOne, u32::from(edge)),
            Self::RoadBuildPair(first, second) => {
                let pair = distinct_pair_id(u32::from(first), u32::from(second), EDGE_COUNT as u32)
                    .ok_or(ActionCodecError::InvalidAction(self))?;
                (H::RoadBuildPair, pair)
            }
        };
        let range = head.range();
        if offset >= range.len {
            return Err(ActionCodecError::InvalidAction(self));
        }
        Ok(range.start + offset)
    }

    fn robber_offset(self, hex: u8, victim: Option<PlayerId>) -> Result<u32, ActionCodecError> {
        if victim.is_some_and(|victim| victim.index() >= SEAT_COUNT) {
            return Err(ActionCodecError::InvalidAction(self));
        }
        let slot = victim.map_or(SEAT_COUNT as u32, |victim| u32::from(victim.get()));
        Ok(u32::from(hex) * VICTIM_SLOTS + slot)
    }

    pub fn decode(id: u32) -> Result<Self, ActionCodecError> {
        use ActionHead as H;
        let range = ACTION_HEADS
            .iter()
            .find(|range| id < range.end())
            .ok_or(ActionCodecError::OutOfRange(id))?;
        let offset = id - range.start;
        let resource = |resource_id| RESOURCES[resource_id as usize];
        Ok(match range.head {
            H::Turn => [Self::RollDice, Self::EndTurn, Self::BuyDevCard][offset as usize],
            H::Discard => Self::Discard(resource(offset)),
            H::Settlement => Self::Settlement(offset as u8),
            H::Road => Self::Road(offset as u8),
            H::City => Self::City(offset as u8),
            H::Robber | H::Knight => {
                let hex = (offset / VICTIM_SLOTS) as u8;
                let slot = offset % VICTIM_SLOTS;
                let victim = (slot < SEAT_COUNT as u32).then_some(PlayerId::new(slot as u8));
                if range.head == H::Robber {
                    Self::Robber { hex, victim }
                } else {
                    Self::Knight { hex, victim }
                }
            }
            H::BankTrade => {
                let kind = [
                    BankTradeKind::BankGeneric,
                    BankTradeKind::PortGeneric,
                    BankTradeKind::PortSpecific,
                ][(offset / BANK_PAIRS) as usize];
                let (give, take) = distinct_pair(offset % BANK_PAIRS, RES_COUNT);
                Self::BankTrade(BankTrade {
                    kind,
                    give: resource(give),
                    take: resource(take),
                })
            }
            H::Monopoly => Self::Monopoly(resource(offset)),
            H::YearOfPlenty => {
                let (first, second) = (0..RES_COUNT)
                    .flat_map(|first| (first..RES_COUNT).map(move |second| (first, second)))
                    .nth(offset as usize)
                    .expect("Year of Plenty offset is in range");
                Self::YearOfPlenty(resource(first), resource(second))
            }
            H::YearOfPlentyOne => Self::YearOfPlentyOne(resource(offset)),
            H::RoadBuildSkip => Self::RoadBuildSkip,
            H::RoadBuildOne => Self::RoadBuildOne(offset as u8),
            H::RoadBuildPair => {
                let (first, second) = distinct_pair(offset, EDGE_COUNT as u32);
                Self::RoadBuildPair(first as u8, second as u8)
            }
        })
    }
}

fn distinct_pair_id(first: u32, second: u32, count: u32) -> Option<u32> {
    (first < count && second < count && first != second)
        .then(|| (count - 1) * first + second - u32::from(second > first))
}

fn distinct_pair(id: u32, count: u32) -> (u32, u32) {
    let first = id / (count - 1);
    let slot = id % (count - 1);
    (first, slot + u32::from(slot >= first))
}
