use std::collections::BTreeMap;

use core_protocol::{TaskTicket, TicketLane};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveLane {
    NeedsYou,
    InReview,
    Working,
    ReadyToMerge,
}

impl ActiveLane {
    pub const ORDER: [Self; 4] = [
        Self::NeedsYou,
        Self::InReview,
        Self::Working,
        Self::ReadyToMerge,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }
}

pub fn toggle_collapsed(collapsed: &mut [bool; 4], lane: ActiveLane) {
    let slot = &mut collapsed[lane.index()];
    *slot = !*slot;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardView {
    lanes: [Vec<String>; 4],
    detached: Vec<String>,
    failed: Vec<String>,
}

impl BoardView {
    pub fn from_tickets(tickets: &BTreeMap<String, TaskTicket>) -> Self {
        let mut board = Self::default();
        for (id, ticket) in tickets {
            if ticket.detached
                && !matches!(ticket.lane, TicketLane::Merged | TicketLane::Failed { .. })
            {
                board.detached.push(id.clone());
                continue;
            }
            let lane = match ticket.lane {
                TicketLane::NeedsYou { .. } => ActiveLane::NeedsYou,
                TicketLane::InReview { .. } => ActiveLane::InReview,
                TicketLane::Working { .. } => ActiveLane::Working,
                TicketLane::ReadyToMerge => ActiveLane::ReadyToMerge,
                TicketLane::Failed { .. } => {
                    board.failed.push(id.clone());
                    continue;
                }
                TicketLane::Merged => continue,
            };
            board.lanes[lane.index()].push(id.clone());
        }
        board
    }

    pub fn lanes(&self, filter: Option<ActiveLane>) -> impl Iterator<Item = ActiveLane> {
        ActiveLane::ORDER
            .into_iter()
            .filter(move |lane| filter.is_none_or(|current| *lane == current))
    }

    pub fn tickets(&self, lane: ActiveLane) -> &[String] {
        &self.lanes[lane.index()]
    }

    pub fn detached(&self, filter: Option<ActiveLane>) -> &[String] {
        if filter.is_none() {
            &self.detached
        } else {
            &[]
        }
    }

    pub fn failures(&self, filter: Option<ActiveLane>) -> &[String] {
        if filter.is_none() { &self.failed } else { &[] }
    }

    pub fn total(&self) -> usize {
        self.lanes.iter().map(Vec::len).sum::<usize>() + self.detached.len() + self.failed.len()
    }

    /// IDs in display order. Filtered and collapsed lanes are omitted.
    pub fn visible_ticket_ids(
        &self,
        filter: Option<ActiveLane>,
        collapsed: [bool; 4],
    ) -> Vec<String> {
        self.lanes(filter)
            .filter(|lane| !collapsed[lane.index()])
            .flat_map(|lane| self.tickets(lane))
            .chain(self.detached(filter))
            .chain(self.failures(filter))
            .cloned()
            .collect()
    }
}
