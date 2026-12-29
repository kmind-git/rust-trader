use std::io::BufRead;

use rust_trader::core::instrument::Instrument;
use rust_trader::core::order::Side;
use rust_trader::fix::session::{Callback, FillView, OrderView};
use rust_trader::runtime::{self, fatal as die, RuntimeSettings};

struct PrintCallback;

impl Callback for PrintCallback {
    fn on_instrument(&mut self, instrument: &Instrument) {
        println!("instrument {} id {}", instrument.symbol, instrument.id);
    }

    fn on_order_status(&mut self, order: &OrderView) {
        let state = if order.state.is_active() {
            "active"
        } else {
            "inactive"
        };
        println!(
            "order {} {} {} {:?} qty {} @ {} remaining {} ({})",
            order.id,
            order.symbol,
            order.side.as_str(),
            order.state,
            d(order.quantity),
            d(order.price),
            d(order.remaining),
            state
        );
    }

    fn on_fill(&mut self, fill: &FillView) {
        println!(
            "fill {} {} {} @ {}",
            fill.symbol,
            fill.side.as_str(),
            d(fill.quantity),
            d(fill.price)
        );
    }
}

/// strip trailing zeros for display ("3.0000" -> "3")
fn d(v: rust_decimal::Decimal) -> String {
    v.normalize().to_string()
}

fn main() {
    let root = runtime::installation_root()
        .unwrap_or_else(|e| die(&format!("unable to locate installation: {e}")));
    let runtime_settings = RuntimeSettings::load(&root)
        .unwrap_or_else(|e| die(&format!("invalid runtime settings: {e}")));
    let mut fix_path = None;
    let mut sender_comp_id = "CLIENT".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-fix" => match args.next() {
                Some(value) if !value.is_empty() => fix_path = Some(value),
                _ => die("-fix requires a settings file path"),
            },
            "-id" => match args.next() {
                Some(value) if !value.is_empty() => sender_comp_id = value,
                _ => die("-id requires a SenderCompID"),
            },
            "-h" | "--help" => {
                println!("usage: client [-fix SETTINGS] [-id SENDER_COMP_ID]");
                return;
            }
            other => die(&format!("unknown argument {other:?}")),
        }
    }

    let mut initiator = runtime_settings
        .connect_initiator(
            "client",
            fix_path.as_deref(),
            &sender_comp_id,
            Box::new(PrintCallback),
        )
        .unwrap_or_else(|e| die(&e));
    println!("commands: buy|sell SYMBOL QTY [PRICE] | modify ID PRICE QTY | cancel ID | quit");
    let stdin = std::io::stdin();
    loop {
        print!("Command?");
        use std::io::Write;
        std::io::stdout().flush().ok();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let parts = runtime::command_fields(&line);
        match parts.first().copied() {
            None => continue,
            Some("quit") => break,
            Some(cmd @ ("buy" | "sell")) => {
                if parts.len() != 3 && parts.len() != 4 {
                    println!("usage: buy|sell SYMBOL QTY [PRICE]");
                    continue;
                }
                let symbol = parts[1];
                let side = if cmd == "buy" { Side::Buy } else { Side::Sell };
                let quantity = match parts[2].parse::<rust_decimal::Decimal>() {
                    Ok(q) => q,
                    Err(_) => {
                        println!("invalid quantity {}", parts[2]);
                        continue;
                    }
                };
                let result = if parts.len() == 4 {
                    match parts[3].parse::<rust_decimal::Decimal>() {
                        Ok(price) => initiator.create_order(symbol, side, rust_trader::core::order::OrderType::Limit, price, quantity),
                        Err(_) => {
                            println!("invalid price {}", parts[3]);
                            continue;
                        }
                    }
                } else {
                    initiator.create_order(symbol, side, rust_trader::core::order::OrderType::Market, rust_decimal::Decimal::ZERO, quantity)
                };
                if let Err(_) = result {
                    println!("unable to submit order: not connected");
                }
            }
            Some("cancel") => match parts.len() {
                2 => match parts[1].parse::<i32>() {
                    Ok(id) => {
                        if initiator.cancel_order(id).is_err() {
                            println!("unable to cancel order {} (unknown id or not connected)", id);
                        }
                    }
                    Err(_) => println!("invalid order id {}", parts[1]),
                },
                _ => println!("usage: cancel ID"),
            },
            Some("modify") => match parts.as_slice() {
                [_, id_text, price_text, quantity_text] => match id_text.parse::<i32>() {
                    Ok(id) => match (price_text.parse::<rust_decimal::Decimal>(), quantity_text.parse::<rust_decimal::Decimal>()) {
                    (Ok(price), Ok(quantity)) => {
                        if initiator.modify_order(id, price, quantity).is_err() {
                            println!("unable to modify order {} (unknown id or not connected)", id);
                        }
                    }
                    _ => println!("invalid price or quantity"),
                },
                    Err(_) => println!("invalid order id {}", id_text),
                },
                _ => println!("usage: modify ID PRICE QTY"),
            },
            Some(other) => println!("unknown command '{}', use buy|sell SYMBOL QTY [PRICE] | modify ID PRICE QTY | cancel ID | quit", other),
        }
    }
    initiator.disconnect();
    // give the reader thread a moment to deliver reports already in flight
    std::thread::sleep(std::time::Duration::from_millis(300));
    println!("we are logged out!");
}
