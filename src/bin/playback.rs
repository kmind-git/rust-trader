use std::io::BufRead;

use rust_trader::fix::session::Callback;
use rust_trader::runtime::{self, fatal as die, RuntimeSettings};

struct NopCallback;

impl Callback for NopCallback {}

/// parse a playback timestamp: "+5s"/"+100ms"/"+2min" style relative offsets, or
/// absolute epoch milliseconds (diffed against the previous line).
fn calc_duration(
    last_timestamp: Option<&str>,
    timestamp: &str,
) -> Result<std::time::Duration, String> {
    if let Some(rest) = timestamp.strip_prefix('+') {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let suffix = &rest[digits.len()..];
        let n: u64 = digits
            .parse()
            .map_err(|e| format!("bad relative timestamp {:?}: {}", timestamp, e))?;
        let unit = match suffix {
            "us" => 1_000u64,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "min" => 60_000_000_000,
            _ => return Err(format!("unknown timestamp suffix {:?}", suffix)),
        };
        return n
            .checked_mul(unit)
            .map(std::time::Duration::from_nanos)
            .ok_or_else(|| format!("relative timestamp {:?} is too large", timestamp));
    }
    // absolute milliseconds: diff against the previous line
    let last =
        last_timestamp.ok_or("previous timestamp must be relative to use absolute timestamps")?;
    if last.starts_with('+') {
        return Err("previous timestamp must be absolute to use absolute timestamps".to_string());
    }
    let last_ms: u64 = last
        .parse()
        .map_err(|e| format!("bad timestamp {:?}: {}", last, e))?;
    let ms: u64 = timestamp
        .parse()
        .map_err(|e| format!("bad timestamp {:?}: {}", timestamp, e))?;
    Ok(std::time::Duration::from_millis(ms.saturating_sub(last_ms)))
}

fn main() {
    let root = runtime::installation_root()
        .unwrap_or_else(|e| die(&format!("unable to locate installation: {e}")));
    let runtime_settings = RuntimeSettings::load(&root)
        .unwrap_or_else(|e| die(&format!("invalid runtime settings: {e}")));
    let mut fix_path = None;
    let mut file_path = if root.join("examples/playback.txt").is_file() {
        root.join("examples/playback.txt")
    } else {
        root.join("configs/playback.txt")
    }
    .to_string_lossy()
    .into_owned();
    let mut speed = 1.0f64;
    let mut sender_comp_id = "PLAYBACK".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-fix" => match args.next() {
                Some(value) if !value.is_empty() => fix_path = Some(value),
                _ => die("-fix requires a settings file path"),
            },
            "-file" => match args.next() {
                Some(value) if !value.is_empty() => file_path = value,
                _ => die("-file requires a playback file path"),
            },
            "-speed" => {
                let value = args.next().unwrap_or_default();
                speed = match value.parse::<f64>() {
                    Ok(value) if value.is_finite() && value > 0.0 => value,
                    _ => die("-speed must be a finite number greater than zero"),
                };
            }
            "-id" => match args.next() {
                Some(value) if !value.is_empty() => sender_comp_id = value,
                _ => die("-id requires a SenderCompID"),
            },
            "-h" | "--help" => {
                println!("usage: playback [-fix SETTINGS] [-file PLAYBACK] [-speed POSITIVE] [-id SENDER_COMP_ID]");
                return;
            }
            other => die(&format!("unknown argument {other:?}")),
        }
    }

    let mut initiator = runtime_settings
        .connect_initiator(
            "playback",
            fix_path.as_deref(),
            &sender_comp_id,
            Box::new(NopCallback),
        )
        .unwrap_or_else(|e| die(&e));

    let file = match std::fs::File::open(&file_path) {
        Ok(file) => file,
        Err(error) => die(&format!(
            "unable to open playback file {file_path}: {error}"
        )),
    };
    let mut last_timestamp: Option<String> = None;
    for line in std::io::BufReader::new(file).lines() {
        let line = match line {
            Ok(line) => line,
            Err(error) => die(&format!(
                "unable to read playback file {file_path}: {error}"
            )),
        };
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts = runtime::command_fields(&line);
        if parts.len() != 6 {
            println!("invalid format {}", line);
            continue;
        }
        let timestamp = parts[0];
        let symbol = parts[1];
        let bid_qty = match parts[2].parse::<rust_decimal::Decimal>() {
            Ok(value) => value,
            Err(_) => die(&format!(
                "bad bid quantity {:?} in line {:?}",
                parts[2], line
            )),
        };
        let bid_price = match parts[3].parse::<rust_decimal::Decimal>() {
            Ok(value) => value,
            Err(_) => die(&format!("bad bid price {:?} in line {:?}", parts[3], line)),
        };
        let ask_qty = match parts[4].parse::<rust_decimal::Decimal>() {
            Ok(value) => value,
            Err(_) => die(&format!(
                "bad ask quantity {:?} in line {:?}",
                parts[4], line
            )),
        };
        let ask_price = match parts[5].parse::<rust_decimal::Decimal>() {
            Ok(value) => value,
            Err(_) => die(&format!("bad ask price {:?} in line {:?}", parts[5], line)),
        };

        initiator
            .quote(symbol, bid_price, bid_qty, ask_price, ask_qty)
            .expect("unable to submit quote");

        let duration = calc_duration(last_timestamp.as_deref(), timestamp).unwrap_or_default();
        if !duration.is_zero() {
            let seconds = duration.as_secs_f64() / speed;
            if !seconds.is_finite() || seconds > std::time::Duration::MAX.as_secs_f64() {
                die("scaled playback delay is too large for the configured -speed");
            }
            std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        }
        last_timestamp = Some(timestamp.to_string());
    }
    initiator.disconnect();
}
