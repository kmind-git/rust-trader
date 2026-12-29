//! Compare release builds with the same order flow and starting book.
use std::time::Instant;

use rust_decimal::Decimal;
use rust_trader::core::exchange::{Engine, NewOrder};
use rust_trader::core::order::{OrderType, Side};
use rust_trader::queue;

const SYMBOL: &str = "BENCH";
const SESSION: &str = "session";
const MID: i32 = 50_000;
const CYCLES: i32 = 2_000;

fn submit(engine: &mut Engine, instrument_id: i64, id: i32, side: Side, price: i32, quantity: i32) {
    engine
        .create_order(
            SESSION,
            NewOrder {
                id,
                instrument_id,
                side,
                order_type: OrderType::Limit,
                price: Decimal::from(price),
                quantity: Decimal::from(quantity),
            },
        )
        .unwrap();
}

fn run(label: &str, levels_per_side: i32, cancelled: i32) {
    let mut engine = Engine::new();
    let instrument = engine.create_instrument(SYMBOL);
    let (sender, reports) = queue::channel();
    engine.register_session(SESSION, sender);
    let mut id = 1;

    for _ in 0..cancelled {
        submit(&mut engine, instrument, id, Side::Buy, MID, 1);
        engine.cancel_order(SESSION, id).unwrap();
        assert_eq!(reports.try_iter().count(), 2);
        id += 1;
    }
    for level in 1..=levels_per_side {
        submit(&mut engine, instrument, id, Side::Buy, MID - level, 1);
        submit(&mut engine, instrument, id + 1, Side::Sell, MID + level, 1);
        assert_eq!(reports.try_iter().count(), 2);
        id += 2;
    }

    let reader = engine.market_data();
    let initial = reader.snapshot(SYMBOL).unwrap();
    // Approximate the FIX engine work between a batch of market-data polls.
    // Time the same expiry checks and actual orders in both implementations.
    let start = Instant::now();
    for cycle in 0..CYCLES {
        engine.expire_day_orders();
        submit(&mut engine, instrument, id, Side::Buy, MID, 1);
        engine.expire_day_orders();
        engine
            .modify_order(SESSION, id, id + 1, Decimal::from(MID), Decimal::TWO)
            .unwrap();
        engine.expire_day_orders();
        let expected_reports = if cycle % 2 == 0 {
            engine.cancel_order(SESSION, id + 1).unwrap();
            3
        } else {
            submit(&mut engine, instrument, id + 2, Side::Sell, MID, 2);
            4
        };
        assert_eq!(reports.try_iter().count(), expected_reports);
        id += 3;
        if cycle % 64 == 0 {
            let snapshot = reader.snapshot(SYMBOL).unwrap();
            assert_eq!(snapshot.book.bids.len(), levels_per_side as usize);
            assert_eq!(snapshot.book.asks.len(), levels_per_side as usize);
        }
    }
    let elapsed = start.elapsed();
    let last = reader.snapshot(SYMBOL).unwrap();
    assert_eq!(last.version - initial.version, u64::from(CYCLES as u32) * 4);
    assert_eq!(last.stats.volume, Decimal::from(CYCLES));
    assert_eq!(last.book.bids.len(), levels_per_side as usize);
    assert_eq!(last.book.asks.len(), levels_per_side as usize);
    println!(
        "{label},{levels_per_side},{cancelled},{},{:.3}",
        CYCLES * 3,
        elapsed.as_secs_f64() * 1_000.0
    );
}

fn main() {
    println!("scenario,initial_levels_per_side,initial_cancelled_orders,requests,elapsed_ms");
    run("shallow", 16, 0);
    run("deep", 8_192, 0);
    run("long_session", 16, 300_000);
}
