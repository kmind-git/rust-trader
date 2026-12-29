//! Latest complete market state, shared independently of the trading lock.
//!
//! Each instrument has one atomic snapshot slot. Readers may skip versions;
//! reading never consumes a snapshot. An owned Arc keeps an older version safe
//! while a publisher replaces the slot. This is not a trade-report transport.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use arc_swap::ArcSwap;
use rpds::RedBlackTreeMapSync;
use rust_decimal::Decimal;

use crate::core::instrument::Instrument;
use crate::core::order::Side;
use crate::core::orderbook::{Book, BookLevel};
use crate::core::stats::Statistics;

/// Book, cumulative statistics and version from a single publication.
/// Version zero represents a known instrument without market activity.
#[derive(Debug)]
pub struct InstrumentSnapshot {
    pub book: Book,
    pub stats: Statistics,
    pub version: u64,
    pub published_at: SystemTime,
}

type Levels = RedBlackTreeMapSync<Decimal, Decimal>;
type Slot = Arc<ArcSwap<Published>>;
type Catalog = BTreeMap<String, Slot>;

/// Immutable depth shares unchanged branches with earlier publications.
/// Materialize the public, contiguous book only when a reader asks for it.
struct Published {
    instrument_id: i64,
    version: u64,
    published_at: SystemTime,
    stats: Statistics,
    bids: Levels,
    asks: Levels,
    snapshot: OnceLock<Arc<InstrumentSnapshot>>,
}

impl Published {
    fn snapshot(&self) -> Arc<InstrumentSnapshot> {
        Arc::clone(self.snapshot.get_or_init(|| {
            let level = |(&price, &quantity)| BookLevel { price, quantity };
            Arc::new(InstrumentSnapshot {
                book: Book {
                    instrument_id: self.instrument_id,
                    sequence: self.version,
                    bids: self.bids.iter().rev().map(level).collect(),
                    asks: self.asks.iter().map(level).collect(),
                },
                stats: self.stats.clone(),
                version: self.version,
                published_at: self.published_at,
            })
        }))
    }
}

/// Cloneable read access; no Engine reference or trading mutex is needed.
#[derive(Clone)]
pub struct MarketDataReader {
    catalog: Arc<ArcSwap<Catalog>>,
}

impl MarketDataReader {
    /// Load one complete version. Concurrent updates can be observed by the
    /// next call; they cannot alter the version returned by this call.
    pub fn snapshot(&self, symbol: &str) -> Option<Arc<InstrumentSnapshot>> {
        self.read(symbol, Published::snapshot)
    }

    pub(crate) fn statistics(&self, symbol: &str) -> Option<Statistics> {
        let mut stats = self.read(symbol, |published| published.stats.clone())?;
        if stats.symbol != symbol {
            stats.symbol = symbol.to_owned();
        }
        Some(stats)
    }

    fn read<T>(&self, symbol: &str, read: impl FnOnce(&Published) -> T) -> Option<T> {
        let catalog = self.catalog.load();
        Some(read(&catalog.get(symbol)?.load()))
    }

    pub fn all_symbols(&self) -> Vec<String> {
        self.catalog.load().keys().cloned().collect()
    }
}

/// The Engine owns the only publisher and serializes its updates. Keeping this
/// separate from the cloneable reader prevents accidental competing publishers.
pub(crate) struct MarketDataPublisher {
    reader: MarketDataReader,
    by_id: HashMap<i64, Slot>,
}

impl MarketDataPublisher {
    pub(crate) fn new() -> Self {
        Self {
            reader: MarketDataReader {
                catalog: Arc::new(ArcSwap::from_pointee(Catalog::new())),
            },
            by_id: HashMap::new(),
        }
    }

    pub(crate) fn reader(&self) -> MarketDataReader {
        self.reader.clone()
    }

    /// Catalog copying happens only on instrument registration, never per tick.
    /// Existing slots survive registration, so existing readers remain live.
    pub(crate) fn register<'a>(&mut self, instruments: impl Iterator<Item = &'a Instrument>) {
        let mut catalog = (**self.reader.catalog.load()).clone();
        for instrument in instruments {
            let slot = self.by_id.entry(instrument.id).or_insert_with(|| {
                Arc::new(ArcSwap::from_pointee(Published {
                    instrument_id: instrument.id,
                    stats: Statistics {
                        symbol: instrument.symbol.clone(),
                        ..Statistics::default()
                    },
                    version: 0,
                    published_at: SystemTime::now(),
                    bids: Levels::new_sync(),
                    asks: Levels::new_sync(),
                    snapshot: OnceLock::new(),
                }))
            });
            catalog.insert(instrument.symbol.clone(), Arc::clone(slot));
        }
        self.reader.catalog.store(Arc::new(catalog));
    }

    pub(crate) fn snapshot(&self, instrument_id: i64) -> Option<Arc<InstrumentSnapshot>> {
        self.by_id
            .get(&instrument_id)
            .map(|slot| slot.load().snapshot())
    }

    pub(crate) fn publish(
        &mut self,
        instrument_id: i64,
        version: u64,
        stats: Statistics,
        changes: impl Iterator<Item = (Side, Decimal, Option<BookLevel>)>,
    ) {
        let slot = self
            .by_id
            .get(&instrument_id)
            .expect("market data instrument must be registered before trading");
        let current = slot.load();
        let (mut bids, mut asks) = (current.bids.clone(), current.asks.clone());
        drop(current);
        for (side, price, level) in changes {
            let levels = match side {
                Side::Buy => &mut bids,
                Side::Sell => &mut asks,
            };
            if let Some(level) = level {
                levels.insert_mut(level.price, level.quantity);
            } else {
                levels.remove_mut(&price);
            }
        }
        slot.store(Arc::new(Published {
            instrument_id,
            bids,
            asks,
            stats,
            version,
            published_at: SystemTime::now(),
            snapshot: OnceLock::new(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_depth_read_can_materialize_an_older_publication() {
        let mut publisher = MarketDataPublisher::new();
        let instrument = Instrument::new(1, "TEST");
        publisher.register(std::iter::once(&instrument));
        let reader = publisher.reader();
        let price = Decimal::ONE;
        let level = |quantity| BookLevel { price, quantity };

        for (version, quantity) in [(1, Decimal::ONE), (2, Decimal::TWO)] {
            let old = publisher.by_id[&instrument.id].load_full();
            publisher.publish(
                instrument.id,
                version,
                Statistics {
                    symbol: instrument.symbol.clone(),
                    bid_qty: quantity,
                    ..Statistics::default()
                },
                std::iter::once((Side::Buy, price, Some(level(quantity)))),
            );
            assert_eq!(reader.statistics("TEST").unwrap().bid_qty, quantity);
            assert!(publisher.by_id[&instrument.id]
                .load()
                .snapshot
                .get()
                .is_none());
            assert!(old.snapshot.get().is_none());
            let before = old.snapshot();
            assert_eq!(before.book.sequence, version - 1);
            assert_eq!(
                before.book.bids.first().map(|level| level.quantity),
                (version == 2).then_some(Decimal::ONE)
            );
        }
        let current = reader.snapshot("TEST").unwrap();
        assert_eq!(current.book.bids[0].quantity, Decimal::TWO);
        assert_eq!(current.stats.bid_qty, Decimal::TWO);
        assert!(Arc::ptr_eq(&current, &reader.snapshot("TEST").unwrap()));
    }
}
