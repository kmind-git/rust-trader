use std::collections::{btree_map, hash_map, BTreeMap, HashMap};
use std::fmt;
use std::time::SystemTime;

use rust_decimal::Decimal;

use super::order::{min_decimal, Order, OrderId, OrderState, OrderType, Side};

/// aggregated price level for book snapshots (mirrors common.BookLevel)
#[derive(Clone, Debug)]
pub struct BookLevel {
    pub price: Decimal,
    pub quantity: Decimal,
}

/// full book snapshot (mirrors common.Book; symbol resolved by callers)
#[derive(Clone, Debug)]
pub struct Book {
    pub instrument_id: i64,
    pub sequence: u64,
    pub bids: Vec<BookLevel>,
    pub asks: Vec<BookLevel>,
}

impl Book {
    pub fn has_bids(&self) -> bool {
        !self.bids.is_empty()
    }
    pub fn has_asks(&self) -> bool {
        !self.asks.is_empty()
    }
}

/// a trade produced by matching, with post-fill snapshots of both sides
#[derive(Clone, Debug)]
pub struct RawTrade {
    pub buyer: Order,
    pub seller: Order,
    pub price: Decimal,
    pub quantity: Decimal,
    pub trade_id: i64,
    pub when: SystemTime,
}

#[derive(Debug, Default)]
struct PriceLevel {
    orders: BTreeMap<i64, Order>,
    index: HashMap<(String, OrderId), i64>,
    total: Decimal,
    next: i64,
}

impl PriceLevel {
    fn snapshot(&self, price: Decimal) -> BookLevel {
        BookLevel {
            price,
            quantity: self.total,
        }
    }
    #[cfg(test)]
    fn top(&self) -> &Order {
        self.orders.first_key_value().unwrap().1
    }
    fn push_back(&mut self, order: Order) -> Result<(), TieredBookError> {
        let key = self.next;
        let next = key.checked_add(1).expect("price level priority exhausted");
        self.insert_at(key, order)?;
        self.next = next;
        Ok(())
    }
    fn insert_at(&mut self, key: i64, order: Order) -> Result<(), TieredBookError> {
        let hash_map::Entry::Vacant(slot) = self.index.entry((order.session_id.clone(), order.id))
        else {
            return Err(TieredBookError::DuplicateOrder);
        };
        self.total += order.remaining;
        slot.insert(key);
        self.orders.insert(key, order);
        Ok(())
    }
    #[cfg(test)]
    fn push_front(&mut self, order: Order) {
        let key = self
            .orders
            .first_key_value()
            .map(|(k, _)| *k - 1)
            .unwrap_or(-1);
        self.insert_at(key, order).unwrap();
    }
    fn remove(&mut self, session: &str, id: OrderId) -> Result<Order, ()> {
        let key = self.index.remove(&(session.to_string(), id)).ok_or(())?;
        let order = self.orders.remove(&key).unwrap();
        self.total -= order.remaining;
        Ok(order)
    }
    fn fill(&mut self, key: i64, quantity: Decimal, price: Decimal) -> Order {
        let btree_map::Entry::Occupied(mut order) = self.orders.entry(key) else {
            unreachable!("indexed order must exist");
        };
        let previous_remaining = order.get().remaining;
        apply_fill(order.get_mut(), quantity, price);
        if order.get().state == OrderState::Filled {
            let filled = order.remove();
            self.index
                .remove(&(filled.session_id.clone(), filled.id))
                .expect("filled order must be indexed");
            self.total -= previous_remaining;
            filled
        } else {
            self.total -= quantity;
            order.get().clone()
        }
    }
}

/// Errors from the tiered (non-matching) book paths. These are internal
/// invariants, not business outcomes: the engine serializes every access,
/// so a lookup miss after successful validation means book/mirror
/// divergence. (docs/tiered-fill-plan.md §3.2)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TieredBookError {
    OrderNotFound,
    DuplicateOrder,
    InvalidExecution(String),
}

impl fmt::Display for TieredBookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TieredBookError::OrderNotFound => write!(f, "order not found in book"),
            TieredBookError::DuplicateOrder => write!(f, "duplicate order in price level"),
            TieredBookError::InvalidExecution(reason) => write!(f, "invalid execution: {reason}"),
        }
    }
}

/// the order book for one instrument: descending bid levels, ascending ask
/// levels, FIFO (price-time priority) within a level.
#[derive(Debug)]
pub struct OrderBook {
    pub instrument_id: i64,
    bids: BTreeMap<Decimal, PriceLevel>,
    asks: BTreeMap<Decimal, PriceLevel>,
    depth_changes: Option<Vec<(Side, Decimal)>>,
}

impl OrderBook {
    pub fn new(instrument_id: i64) -> OrderBook {
        OrderBook {
            instrument_id,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            depth_changes: None,
        }
    }

    pub(crate) fn with_depth_tracking(instrument_id: i64) -> Self {
        Self {
            depth_changes: Some(Vec::new()),
            ..Self::new(instrument_id)
        }
    }

    pub(crate) fn drain_depth_changes(
        &mut self,
    ) -> impl Iterator<Item = (Side, Decimal, Option<BookLevel>)> + '_ {
        let (bids, asks) = (&self.bids, &self.asks);
        if let Some(changes) = self.depth_changes.as_mut() {
            // A batch may touch a level repeatedly. Publish its final value.
            changes.sort_unstable_by_key(|&(side, price)| (side == Side::Buy, price));
            changes.dedup();
        }
        self.depth_changes
            .iter_mut()
            .flat_map(|changes| changes.drain(..))
            .map(move |(side, price)| {
                let levels = match side {
                    Side::Buy => bids,
                    Side::Sell => asks,
                };
                let change = levels
                    .get_key_value(&price)
                    .map(|(&key, level)| level.snapshot(key));
                (side, price, change)
            })
    }

    pub(crate) fn top_level(&self, side: Side) -> Option<BookLevel> {
        let (&price, level) = match side {
            Side::Buy => self.bids.last_key_value(),
            Side::Sell => self.asks.first_key_value(),
        }?;
        Some(level.snapshot(price))
    }

    /// Match an incoming order and rest the limit remainder or cancel the
    /// market remainder. Returns trades and the final incoming order state.
    pub fn add(&mut self, mut order: Order) -> (Vec<RawTrade>, Option<Order>) {
        order.state = OrderState::Booked;
        let (same_side, opposite) = match order.side {
            Side::Buy => (&mut self.bids, &mut self.asks),
            Side::Sell => (&mut self.asks, &mut self.bids),
        };
        let price = order.effective_price();
        let trades = Self::match_order(&mut order, opposite, price, &mut self.depth_changes);
        if order.state != OrderState::Filled {
            if order.order_type == OrderType::Market && order.remaining > Decimal::ZERO {
                order.state = OrderState::Cancelled;
            } else {
                same_side
                    .entry(price)
                    .or_default()
                    .push_back(order.clone())
                    .expect("duplicate order in price level");
                record_depth_change(&mut self.depth_changes, order.side, price);
            }
        }
        (trades, Some(order))
    }

    /// The real book starts uncrossed, so every new trade involves the
    /// incoming order and the best resting order on the opposite side.
    fn match_order(
        incoming: &mut Order,
        opposite: &mut BTreeMap<Decimal, PriceLevel>,
        limit: Decimal,
        depth_changes: &mut Option<Vec<(Side, Decimal)>>,
    ) -> Vec<RawTrade> {
        let mut trades = Vec::new();
        let mut when = None;
        while let Some(mut best) = match incoming.side {
            Side::Buy => opposite.first_entry().filter(|level| *level.key() <= limit),
            Side::Sell => opposite.last_entry().filter(|level| *level.key() >= limit),
        } {
            let depth_price = *best.key();
            let level = best.get_mut();
            let (&key, resting) = level.orders.first_key_value().unwrap();
            let (bid, ask) = match incoming.side {
                Side::Buy => (&*incoming, resting),
                Side::Sell => (resting, &*incoming),
            };
            let price = if bid.arrival < ask.arrival {
                bid.price
            } else {
                ask.price
            };
            let quantity = min_decimal(bid.remaining, ask.remaining);
            let when = *when.get_or_insert_with(SystemTime::now);
            apply_fill(incoming, quantity, price);
            let resting = level.fill(key, quantity, price);
            record_depth_change(depth_changes, resting.side, depth_price);
            if level.orders.is_empty() {
                best.remove();
            }
            let (buyer, seller) = match incoming.side {
                Side::Buy => (incoming.clone(), resting),
                Side::Sell => (resting, incoming.clone()),
            };
            trades.push(RawTrade {
                buyer,
                seller,
                price,
                quantity,
                trade_id: 0,
                when,
            });
            if incoming.state == OrderState::Filled {
                break;
            }
        }
        trades
    }

    /// Tiered mode: rest an order without running matching. The level key is
    /// the plain `price`, never the market-order sentinel
    /// `effective_price()`: every removal path (cancel/modify/expire/
    /// disconnect) looks orders up by the recorded `order.price`, and tiered
    /// market orders carry their normalized fill price in that field. State is
    /// derived from cum (Booked/PartialFill), unlike `add()` which resets to
    /// Booked. (docs/tiered-fill-plan.md §3.2)
    pub(crate) fn insert_only(&mut self, mut order: Order) -> Result<Order, TieredBookError> {
        if order.remaining <= Decimal::ZERO {
            return Err(TieredBookError::InvalidExecution(format!(
                "resting order {} must have positive remaining, got {}",
                order.id, order.remaining
            )));
        }
        order.state = if order.cum_quantity.is_zero() {
            OrderState::Booked
        } else {
            OrderState::PartialFill
        };
        self.levels(order.side)
            .entry(order.price)
            .or_default()
            .push_back(order.clone())?;
        record_depth_change(&mut self.depth_changes, order.side, order.price);
        Ok(order)
    }

    /// Tiered mode: apply one fixed fill to an order resting at `key_price`.
    /// Shares the same fill accounting with real matching.
    pub(crate) fn execute(
        &mut self,
        session: &str,
        id: OrderId,
        side: Side,
        key_price: Decimal,
        qty: Decimal,
        fill_price: Decimal,
    ) -> Result<Order, TieredBookError> {
        if qty <= Decimal::ZERO || fill_price <= Decimal::ZERO {
            return Err(TieredBookError::InvalidExecution(format!(
                "fill quantity {qty} and price {fill_price} must be positive"
            )));
        }
        let btree_map::Entry::Occupied(mut entry) = self.levels(side).entry(key_price) else {
            return Err(TieredBookError::OrderNotFound);
        };
        let level = entry.get_mut();
        let key = *level
            .index
            .get(&(session.to_string(), id))
            .ok_or(TieredBookError::OrderNotFound)?;
        let order = &level.orders[&key];
        if !order.state.is_active() {
            return Err(TieredBookError::InvalidExecution(format!(
                "order {id} is not active ({:?})",
                order.state
            )));
        }
        if qty > order.remaining {
            return Err(TieredBookError::InvalidExecution(format!(
                "fill quantity {qty} exceeds remaining {}",
                order.remaining
            )));
        }
        let order = level.fill(key, qty, fill_price);
        if level.orders.is_empty() {
            entry.remove();
        }
        record_depth_change(&mut self.depth_changes, side, key_price);
        Ok(order)
    }

    fn levels(&mut self, side: Side) -> &mut BTreeMap<Decimal, PriceLevel> {
        match side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        }
    }

    /// remove an order from the book; an active order becomes Cancelled.
    /// Mirrors orderBook.remove.
    pub fn remove(
        &mut self,
        session_id: &str,
        id: OrderId,
        side: Side,
        price: Decimal,
    ) -> Result<Order, ()> {
        let btree_map::Entry::Occupied(mut entry) = self.levels(side).entry(price) else {
            return Err(());
        };
        let level = entry.get_mut();
        let mut removed = level.remove(session_id, id)?;
        if level.orders.is_empty() {
            entry.remove();
        }
        if removed.state.is_active() {
            removed.state = OrderState::Cancelled;
        }
        record_depth_change(&mut self.depth_changes, side, price);
        Ok(removed)
    }

    /// aggregate remaining quantity per price level
    pub fn build_book(&self) -> Book {
        Book {
            instrument_id: self.instrument_id,
            sequence: 0,
            bids: build_levels(self.bids.iter().rev()),
            asks: build_levels(self.asks.iter()),
        }
    }
}

fn build_levels<'a>(levels: impl Iterator<Item = (&'a Decimal, &'a PriceLevel)>) -> Vec<BookLevel> {
    levels
        .map(|(&price, level)| level.snapshot(price))
        .collect()
}

fn record_depth_change(changes: &mut Option<Vec<(Side, Decimal)>>, side: Side, price: Decimal) {
    let Some(changes) = changes else {
        return;
    };
    if changes.last() != Some(&(side, price)) {
        changes.push((side, price));
    }
}

/// Update the execution accounting carried by an order snapshot.  The engine
/// rejects non-positive order quantities at its public boundary, so a normal
/// match always has a strictly positive quantity here.  Keeping the weighted
/// average in the order itself avoids losing the history when a partially
/// filled order is cancel/replaced.
fn apply_fill(order: &mut Order, quantity: Decimal, price: Decimal) {
    let previous_cum = order.cum_quantity;
    let new_cum = previous_cum + quantity;
    if new_cum.is_zero() {
        order.avg_price = Decimal::ZERO;
    } else {
        order.avg_price = (order.avg_price * previous_cum + price * quantity) / new_cum;
    }
    order.cum_quantity = new_cum;
    order.remaining -= quantity;
    order.state = if order.remaining.is_zero() {
        OrderState::Filled
    } else {
        OrderState::PartialFill
    };
}

#[cfg(test)]
mod tests {
    use super::super::instrument::Instrument;
    use super::*;

    fn limit(
        session: &str,
        id: OrderId,
        inst: &Instrument,
        side: Side,
        price: &str,
        qty: &str,
        arrival: u64,
    ) -> Order {
        Order::limit(
            session,
            id,
            inst.id,
            side,
            price.parse().unwrap(),
            qty.parse().unwrap(),
            arrival,
        )
    }

    #[test]
    fn aggregate_and_index_stay_consistent_through_mixed_operations() {
        let mut book = OrderBook::with_depth_tracking(1);
        let (mut bids, mut asks) = (BTreeMap::new(), BTreeMap::new());
        for id in 1..=1000 {
            let side = if id % 3 == 0 { Side::Sell } else { Side::Buy };
            book.add(Order::limit(
                "mixed",
                id,
                1,
                side,
                Decimal::from(95 + id % 11),
                Decimal::from(1 + id % 5),
                id as u64,
            ));
            if id % 4 == 0 {
                let previous = id - 2;
                let previous_side = if previous % 3 == 0 {
                    Side::Sell
                } else {
                    Side::Buy
                };
                let _ = book.remove(
                    "mixed",
                    previous,
                    previous_side,
                    Decimal::from(95 + previous % 11),
                );
            }
            for (side, price, change) in book.drain_depth_changes() {
                let levels = match side {
                    Side::Buy => &mut bids,
                    Side::Sell => &mut asks,
                };
                if let Some(level) = change {
                    levels.insert(price, level.quantity);
                } else {
                    levels.remove(&price);
                }
            }
            for (published, actual) in [(&bids, &book.bids), (&asks, &book.asks)] {
                assert_eq!(published.len(), actual.len());
                for (price, level) in actual {
                    assert_eq!(published.get(price), Some(&level.total));
                    assert_eq!(
                        level.total,
                        level.orders.values().map(|o| o.remaining).sum::<Decimal>()
                    );
                    assert_eq!(level.index.len(), level.orders.len());
                    assert!(!level.orders.is_empty());
                    for (key, order) in &level.orders {
                        assert_eq!(
                            level.index.get(&(order.session_id.clone(), order.id)),
                            Some(key)
                        );
                    }
                }
            }
        }
    }

    // --- order list tests ---

    #[test]
    fn test_order_list_push_back() {
        let inst = Instrument::new(1, "AAPL");
        let mut level = PriceLevel::default();
        let o1 = limit("c1", 1, &inst, Side::Buy, "100", "10", 1);
        let o2 = limit("c1", 2, &inst, Side::Buy, "100", "20", 2);

        level.push_back(o1.clone()).unwrap();
        assert_eq!(level.orders.len(), 1);
        assert_eq!(level.top().id, o1.id);

        level.push_back(o2.clone()).unwrap();
        assert_eq!(level.orders.len(), 2);
        assert_eq!(level.top().id, o1.id); // o2 is at the back
    }

    #[test]
    fn test_order_list_push_front() {
        let inst = Instrument::new(1, "AAPL");
        let mut level = PriceLevel::default();
        let o1 = limit("c1", 1, &inst, Side::Buy, "100", "10", 1);
        let o2 = limit("c1", 2, &inst, Side::Buy, "100", "20", 2);

        level.push_back(o1.clone()).unwrap();
        level.push_front(o2.clone()); // goes to the front

        assert_eq!(level.orders.len(), 2);
        assert_eq!(level.top().id, o2.id);
    }

    #[test]
    fn test_order_list_remove() {
        let inst = Instrument::new(1, "AAPL");
        let mut level = PriceLevel::default();
        let o1 = limit("c1", 1, &inst, Side::Buy, "100", "10", 1);
        let o2 = limit("c1", 2, &inst, Side::Buy, "100", "20", 2);
        let o3 = limit("c1", 3, &inst, Side::Buy, "100", "30", 3);

        // removing from empty
        assert!(level.remove("c1", 1).is_err());

        level.push_back(o1.clone()).unwrap();
        level.push_back(o2.clone()).unwrap();
        level.push_back(o3.clone()).unwrap();

        // remove middle
        assert!(level.remove("c1", 2).is_ok());
        assert_eq!(level.orders.len(), 2);

        // remove head
        assert!(level.remove("c1", 1).is_ok());
        assert_eq!(level.orders.len(), 1);
        assert_eq!(level.top().id, o3.id);

        // remove tail (also head)
        assert!(level.remove("c1", 3).is_ok());
        assert_eq!(level.orders.len(), 0);
    }

    // --- order book tests ---

    #[test]
    fn test_order_book() {
        let inst = Instrument::new(0, "TEST");
        let mut ob = OrderBook::new(inst.id);

        let o1 = limit("X", 1, &inst, Side::Buy, "100", "10", 1);
        let o2 = limit("X", 2, &inst, Side::Sell, "110", "10", 2);

        let _ = ob.add(o1);
        let _ = ob.add(o2);

        let b = ob.build_book();
        assert_eq!(b.bids.len(), 1, "incorrect bids");
        assert_eq!(b.asks.len(), 1, "incorrect asks");

        let o3 = limit("X", 3, &inst, Side::Buy, "100", "10", 3);
        let o4 = limit("X", 4, &inst, Side::Buy, "99", "30", 4);

        let _ = ob.add(o3);
        let b = ob.build_book();
        assert_eq!(b.bids.len(), 1, "incorrect bids");

        let _ = ob.add(o4);
        let b = ob.build_book();
        assert_eq!(b.bids.len(), 2, "incorrect bids");
        assert_eq!(b.asks.len(), 1, "incorrect asks");
        assert_eq!(b.bids[0].quantity, "20".parse().unwrap(), "wrong quantity");

        assert!(ob.remove("X", 4, Side::Buy, "99".parse().unwrap()).is_ok());
        let b = ob.build_book();
        assert_eq!(b.bids.len(), 1, "incorrect bids");
        assert_eq!(b.asks.len(), 1, "incorrect asks");
        assert_eq!(b.bids[0].quantity, "20".parse().unwrap(), "wrong quantity");

        assert!(ob.remove("X", 3, Side::Buy, "100".parse().unwrap()).is_ok());
        let b = ob.build_book();
        assert_eq!(b.bids.len(), 1, "incorrect bids");
        assert_eq!(b.asks.len(), 1, "incorrect asks");
        assert_eq!(b.bids[0].quantity, "10".parse().unwrap(), "wrong quantity");
    }

    #[test]
    fn test_order_match() {
        let inst = Instrument::new(0, "TEST");
        let mut ob = OrderBook::new(inst.id);

        let o1 = limit("X", 1, &inst, Side::Buy, "110", "20", 1);
        let o2 = limit("X", 2, &inst, Side::Sell, "100", "10", 2);

        let _ = ob.add(o1);
        let (trades, _) = ob.add(o2);

        let b = ob.build_book();
        assert_eq!(b.bids.len(), 1, "incorrect bids");
        assert_eq!(b.asks.len(), 0, "incorrect asks");
        assert_eq!(trades.len(), 1, "wrong trades");
        assert_eq!(trades[0].quantity, "10".parse().unwrap(), "wrong trade qty");
    }

    #[test]
    fn test_order_match_sweep() {
        let inst = Instrument::new(0, "TEST");
        let mut ob = OrderBook::new(inst.id);

        let o1 = limit("X", 1, &inst, Side::Buy, "100", "20", 1);
        let o2 = limit("X", 2, &inst, Side::Buy, "90", "20", 2);
        let o3 = limit("X", 3, &inst, Side::Sell, "80", "30", 3);

        let _ = ob.add(o1);
        let _ = ob.add(o2);
        let (trades, _) = ob.add(o3);

        let b = ob.build_book();
        assert_eq!(b.bids.len(), 1, "incorrect bids");
        assert_eq!(b.asks.len(), 0, "incorrect asks");
        assert_eq!(trades.len(), 2, "wrong trades");
        assert_eq!(trades[0].quantity, "20".parse().unwrap(), "wrong trade qty");
        assert_eq!(trades[1].quantity, "10".parse().unwrap(), "wrong trade qty");
    }

    #[test]
    fn test_market_order_cancel_remainder() {
        let inst = Instrument::new(0, "TEST");
        let mut ob = OrderBook::new(inst.id);
        let _ = ob.add(limit("X", 1, &inst, Side::Buy, "100", "10", 1));
        let (trades, final_state) = ob.add(Order::market(
            "X",
            2,
            inst.id,
            Side::Sell,
            "25".parse().unwrap(),
            2,
        ));
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].quantity, "10".parse().unwrap());
        // nothing rests: the 15 share remainder is cancelled
        let b = ob.build_book();
        assert_eq!(b.bids.len(), 0);
        assert_eq!(b.asks.len(), 0);
        // the fill snapshot shows the fill-time state; the cancelled remainder
        // shows up in the final state of the order
        assert_eq!(trades[0].seller.state, OrderState::PartialFill);
        assert_eq!(final_state.as_ref().unwrap().state, OrderState::Cancelled);
        assert_eq!(
            final_state.as_ref().unwrap().remaining,
            "15".parse().unwrap()
        );
    }

    #[test]
    fn test_trade_price_is_resting_order_price() {
        let inst = Instrument::new(0, "TEST");
        let mut ob = OrderBook::new(inst.id);
        let _ = ob.add(limit("a", 1, &inst, Side::Buy, "101", "5", 1));
        let (trades, _) = ob.add(limit("b", 1, &inst, Side::Sell, "99", "5", 2));
        assert_eq!(trades.len(), 1);
        // buyer rested first, so the trade happens at the buyer's price
        assert_eq!(trades[0].price, "101".parse().unwrap());
    }
}
