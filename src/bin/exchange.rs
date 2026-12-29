use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rust_trader::core::exchange::{Engine, FillPolicy, MAX_TIER_FILLS};
use rust_trader::core::orderbook::Book;
use rust_trader::fix::config::{ConfigError, FixConfig, SessionSettings};
use rust_trader::fix::log::{LogConfig, SessionLog};
use rust_trader::fix::session::{bind_acceptor_on, run_acceptor_on, AcceptorConfig, Admission};
use rust_trader::rest;
use rust_trader::runtime::{self, fatal as die, ReadyFile, RuntimeSettings};

const ACCEPTOR_SECTION: &str = "acceptor [SESSION]";

fn main() {
    let root = runtime::installation_root()
        .unwrap_or_else(|e| die(&format!("unable to locate installation: {e}")));
    let runtime_settings = RuntimeSettings::load(&root)
        .unwrap_or_else(|e| die(&format!("invalid runtime settings: {e}")));
    let mut fix_path = None;
    let mut instruments_path = root
        .join("configs/instruments.txt")
        .to_string_lossy()
        .into_owned();
    let mut port = runtime_settings.value("REST_PORT", "8080");
    let mut server_mode = false;
    let mut check_only = false;
    let mut ready_path = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = |message| {
            args.next()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| die(message))
        };
        match arg.as_str() {
            "-fix" => fix_path = Some(value("-fix requires a settings file path")),
            "-instruments" => {
                instruments_path = value("-instruments requires an instruments file path")
            }
            "-port" => port = value("-port requires a REST port"),
            "--server" => server_mode = true,
            "--check" => check_only = true,
            "--ready-file" => {
                ready_path = Some(PathBuf::from(value("--ready-file requires a path")))
            }
            "-h" | "--help" => {
                println!("usage: exchange [-fix SETTINGS] [-instruments FILE] [-port REST_PORT] [--server] [--check] [--ready-file PATH]");
                return;
            }
            other => die(&format!("unknown argument {other:?}")),
        }
    }

    let rest_port = match port.parse::<u16>() {
        Ok(value) if value > 0 => value,
        _ => die("-port must be an integer between 1 and 65535"),
    };
    let bind_ip = runtime_settings
        .bind_ip()
        .unwrap_or_else(|e| die(&e.to_string()));

    runtime_settings
        .init_logging("exchange")
        .unwrap_or_else(|e| die(&format!("unable to initialize application log: {e}")));

    let default_fix_path = root.join("configs/qf_exchange_settings");
    let explicit_fix_path = fix_path.is_some();
    let fix_path = fix_path.as_deref().map_or(
        default_fix_path.to_string_lossy(),
        std::borrow::Cow::Borrowed,
    );
    let fix_config = FixConfig::load_file(&fix_path)
        .unwrap_or_else(|e| die(&format!("unable to load fix settings {fix_path}: {e}")));
    let sessions = fix_config.acceptors();
    let first = sessions.first().unwrap_or_else(|| {
        die_config(ConfigError::Missing {
            section: "[SESSION]".to_string(),
            key: "acceptor session".to_string(),
        })
    });
    let begin_string = required(first, "BeginString");
    let sender_comp_id = required(first, "SenderCompID");
    let port = acceptor_port(first);
    FixConfig::validate_supported_runtime(first).unwrap_or_else(|error| die_config(error));
    let policy = if fix_config.get("FillPolicy") == Some("Tiered") {
        FillPolicy::Tiered
    } else {
        FillPolicy::Real
    };
    let engine = Arc::new(Mutex::new(Engine::with_fill_policy(policy)));
    if let Err(e) = engine.lock().unwrap().load_instruments(&instruments_path) {
        die(&format!(
            "unable to load instruments {instruments_path}: {e}"
        ));
    }
    if policy == FillPolicy::Tiered {
        log::info!("fill policy: {policy:?} (MAX_TIER_FILLS={MAX_TIER_FILLS})");
    } else {
        log::info!("fill policy: {policy:?}");
    }
    let base_log = acceptor_log(&root, first);
    let dynamic = first
        .bool("DynamicSessions", false)
        .unwrap_or_else(|error| die_config(error));
    let mut targets = Vec::new();
    let mut session_logs = std::collections::HashMap::new();
    for session in &sessions {
        FixConfig::validate_supported_runtime(session).unwrap_or_else(|error| die_config(error));
        if required(session, "BeginString") != begin_string
            || required(session, "SenderCompID") != sender_comp_id
        {
            die("all acceptor SESSION rows must use the same BeginString and SenderCompID");
        }
        if acceptor_port(session) != port {
            die("all acceptor SESSION rows must use the same SocketAcceptPort");
        }
        let session_log = acceptor_log(&root, session);
        if session_log.enabled {
            // Preflight both daily files before exposing any service.
            SessionLog::new(
                &session_log.dir,
                begin_string,
                sender_comp_id,
                session.get("TargetCompID").unwrap_or("preflight"),
            )
            .unwrap_or_else(|e| {
                die(&format!(
                    "FIX log directory {} is not writable: {e}",
                    session_log.dir
                ))
            });
        }
        if let Some(target) = session.get("TargetCompID") {
            session_logs.insert(target.to_string(), session_log);
            targets.push(target.to_string());
        } else if !dynamic {
            die_config(ConfigError::Missing {
                section: ACCEPTOR_SECTION.to_string(),
                key: "TargetCompID".to_string(),
            });
        }
        if let Some(declared) = session.get("TargetCompIDs") {
            // The settings loader rejects empty entries in this list.
            targets.extend(declared.split(',').map(|value| value.trim().to_string()));
        }
    }
    targets.sort();
    targets.dedup();
    let admission = if dynamic {
        Admission::Dynamic
    } else {
        if targets.is_empty() {
            die("acceptor requires at least one TargetCompID when DynamicSessions=N");
        }
        Admission::Declared(targets)
    };
    let port = if explicit_fix_path {
        port
    } else {
        runtime_settings
            .fix_port(port)
            .unwrap_or_else(|e| die(&e.to_string()))
    };
    let sequence_dir = if explicit_fix_path {
        std::path::PathBuf::from(format!("{fix_path}.seq"))
    } else {
        root.join("state/fix")
    };
    runtime::check_writable_dir(&sequence_dir)
        .unwrap_or_else(|e| die(&format!("FIX sequence directory is not writable: {e}")));
    let acceptor_cfg = AcceptorConfig {
        sequence_dir,
        port,
        sender_comp_id: sender_comp_id.to_owned(),
        begin_string: begin_string.to_owned(),
        log: base_log,
        session_logs,
        admission,
    };

    if let Some(path) = &ready_path {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            runtime::check_writable_dir(parent)
                .unwrap_or_else(|e| die(&format!("readiness directory is not writable: {e}")));
        }
        if path.exists() {
            die("readiness file already exists; remove stale instance state before starting");
        }
    }
    let fix_addr = SocketAddr::new(bind_ip, port);
    let rest_addr = SocketAddr::new(bind_ip, rest_port);
    if check_only {
        println!("configuration and log permissions OK (FIX {fix_addr}, REST {rest_addr}); no listeners opened");
        return;
    }
    let listener = bind_acceptor_on(&acceptor_cfg, bind_ip)
        .unwrap_or_else(|e| die(&format!("unable to bind FIX listener: {e}")));

    // read-only REST api
    if let Err(e) = rest::start(Arc::clone(&engine), &rest_addr.to_string()) {
        die(&format!("unable to start web server: {e}"));
    }
    let _ready = ready_path.as_ref().map(|path| {
        ReadyFile::create(path)
            .unwrap_or_else(|e| die(&format!("unable to publish readiness: {e}")))
    });
    log::info!("ready: FIX {fix_addr}, REST {rest_addr}");

    // Service mode keeps the listener on the main thread and never reads stdin.
    // The service manager owns process lifetime; this does not daemonize/fork.
    if server_mode {
        if let Err(e) = run_acceptor_on(engine, acceptor_cfg, listener) {
            die(&format!("FIX acceptor failed: {e}"));
        }
        return;
    }

    // FIX acceptor
    {
        let engine = Arc::clone(&engine);
        std::thread::spawn(move || {
            if let Err(e) = run_acceptor_on(engine, acceptor_cfg, listener) {
                log::error!("FIX acceptor failed: {}", e);
                std::process::exit(1);
            }
        });
    }

    // interactive console
    println!("use 'help' to get a list of commands");
    let mut line = String::new();
    loop {
        print!("Command?");
        io::stdout().flush().ok();
        line.clear();
        if io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let mut parts = runtime::command_fields(&line).into_iter();
        match parts.next() {
            None => continue,
            Some("help") => {
                println!("The available commands are: quit, sessions, book SYMBOL, list")
            }
            Some("quit") => break,
            Some("sessions") => {
                println!(
                    "Active sessions: {}",
                    engine.lock().unwrap().session_ids().join(",")
                );
            }
            Some("book") => match parts.next() {
                Some(symbol) => match engine.lock().unwrap().book(symbol) {
                    Some(book) => println!("{}", format_book(symbol, &book)),
                    None => println!("no book for {}", symbol),
                },
                None => println!("usage: book SYMBOL"),
            },
            Some("list") => {
                for symbol in engine.lock().unwrap().all_symbols() {
                    println!("{}", symbol);
                }
            }
            Some(other) => println!("Unknown command, '{}' use 'help'", other),
        }
    }
}

fn required<'a>(settings: &'a SessionSettings, key: &str) -> &'a str {
    settings
        .required(ACCEPTOR_SECTION, key)
        .unwrap_or_else(|error| die_config(error))
}

fn acceptor_port(settings: &SessionSettings) -> u16 {
    settings
        .required_u16(ACCEPTOR_SECTION, "SocketAcceptPort")
        .unwrap_or_else(|error| die_config(error))
}

fn acceptor_log(root: &Path, settings: &SessionSettings) -> LogConfig {
    let mut log = LogConfig::from_settings(settings, "logs/exchange")
        .unwrap_or_else(|error| die_config(error));
    log.dir = runtime::resolve(root, &log.dir)
        .to_string_lossy()
        .into_owned();
    log
}

fn die_config(error: ConfigError) -> ! {
    die(&error.to_string())
}

fn format_book(symbol: &str, book: &Book) -> String {
    let levels = |levels: &[rust_trader::core::orderbook::BookLevel]| -> String {
        levels
            .iter()
            .map(|l| format!("{} @ {}", l.quantity, l.price))
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "book:{} bids: {} asks: {}",
        symbol,
        levels(&book.bids),
        levels(&book.asks)
    )
}
