//! FIX session layer. The acceptor (exchange side) and initiator (client
//! side) share the same framing and writer-thread design: the writer owns the
//! outbound sequence number, the reader validates inbound sequence numbers and
//! dispatches decoded messages.

use crate::queue::{self as mpsc, Sender};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, ErrorKind, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rust_decimal::Decimal;

use crate::core::exchange::{Engine, EngineError, NewOrder, Report, ReportSink};
use crate::core::instrument::Instrument;
use crate::core::order::{OrderId, OrderState, OrderType, Side};

use super::codec::{self, msg_type, Inbound};
use super::frame;
use super::log::{LogConfig, SessionLog};
use super::sequence_store::SequenceStore;

// ---------- shared plumbing ----------

/// a boolean flag threads set and callers wait on with a timeout
/// (mirrors common.StatusBool)
#[derive(Clone)]
pub struct Signal(Arc<(Mutex<bool>, Condvar)>);

impl Signal {
    pub fn new() -> Signal {
        Signal(Arc::new((Mutex::new(false), Condvar::new())))
    }
    pub fn set(&self) {
        let (lock, cvar) = &*self.0;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    pub fn reset(&self) {
        let (lock, _) = &*self.0;
        *lock.lock().unwrap() = false;
    }
    pub fn get(&self) -> bool {
        *self.0 .0.lock().unwrap()
    }
    pub fn wait_for(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.0;
        let guard = cvar
            .wait_timeout_while(lock.lock().unwrap(), timeout, |v| !*v)
            .unwrap();
        *guard.0
    }
}

/// messages handed to the writer thread, which owns the outbound sequence
/// number and does the framing
#[derive(Debug)]
pub enum OutMsg {
    Report(Report),
    Message {
        msg_type: &'static str,
        fields: Vec<(u32, String)>,
    },
    /// sequence reset answering a ResendRequest: we persist nothing, so we
    /// tell the counterparty to jump over the requested range
    GapFill {
        begin_seq: u64,
        end_seq: u64,
    },
    /// Acceptor's final Logout reply/error: send it after already queued
    /// reports, then close without generating any later heartbeat/message.
    LogoutAndShutdown {
        fields: Vec<(u32, String)>,
    },
    Shutdown,
}

impl OutMsg {
    fn message(msg_type: &'static str, fields: Vec<(u32, String)>) -> Self {
        Self::Message { msg_type, fields }
    }
}

/// Move engine reports directly into the same bounded mailbox as session
/// messages. There is no intermediate queue or reader-thread report pump.
struct FixReportSink(Sender<OutMsg>);

impl ReportSink for FixReportSink {
    fn try_send(&self, report: Report) -> Result<(), TrySendError<Report>> {
        self.0
            .send(OutMsg::Report(report))
            .map_err(|error| match error {
                TrySendError::Full(OutMsg::Report(report)) => TrySendError::Full(report),
                TrySendError::Disconnected(OutMsg::Report(report)) => {
                    TrySendError::Disconnected(report)
                }
                _ => unreachable!("the rejected value is the report just submitted"),
            })
    }
}

struct WriterState {
    stream: TcpStream,
    begin_string: String,
    sender_comp_id: String,
    target_comp_id: String,
    seq: u64,
    log: SessionLog,
    store: Option<Arc<SequenceStore>>,
    wire_ids: Option<Arc<Mutex<WireIdMap>>>,
}

impl WriterState {
    fn frame(&mut self, kind: &'static str, fields: &[(u32, String)]) -> Vec<u8> {
        self.seq = self.seq.saturating_add(1);
        frame::frame(
            &self.begin_string,
            kind,
            self.seq,
            &self.sender_comp_id,
            &self.target_comp_id,
            fields,
        )
    }
}

/// FIX ClOrdID is a STRING. The matching engine currently uses an i32 key, so
/// each live connection keeps a lossless wire-to-engine mapping. Numeric IDs
/// retain their value when possible for compatibility with the existing API.
#[derive(Default)]
struct WireIdMap {
    wire_to_internal: HashMap<Arc<str>, OrderId>,
    internal_to_wire: HashMap<OrderId, Arc<str>>,
    next_internal: OrderId,
}

impl WireIdMap {
    fn new() -> Self {
        Self {
            next_internal: 1,
            ..Self::default()
        }
    }

    fn fresh(&mut self, wire: &str) -> Result<OrderId, String> {
        if wire.is_empty() {
            return Err("ClOrdID must not be empty".to_string());
        }
        let wire = Arc::<str>::from(wire);
        let Entry::Vacant(entry) = self.wire_to_internal.entry(wire.clone()) else {
            return Err("duplicate ClOrdID".into());
        };
        let preferred = wire
            .parse::<OrderId>()
            .ok()
            .filter(|id| *id > 0 && *id != crate::core::exchange::QUOTE_ORDER_ID);
        let id = match preferred {
            Some(id) if !self.internal_to_wire.contains_key(&id) => id,
            _ => {
                let start = self.next_internal.max(1);
                let mut candidate = start;
                loop {
                    if candidate > 0
                        && candidate != crate::core::exchange::QUOTE_ORDER_ID
                        && !self.internal_to_wire.contains_key(&candidate)
                    {
                        self.next_internal = candidate.saturating_add(1).max(1);
                        break candidate;
                    }
                    candidate = candidate
                        .checked_add(1)
                        .ok_or_else(|| "too many ClOrdIDs".to_string())?;
                }
            }
        };
        entry.insert(id);
        self.internal_to_wire.insert(id, wire);
        Ok(id)
    }

    fn wire_for(&self, id: OrderId) -> Option<&str> {
        self.internal_to_wire.get(&id).map(Arc::as_ref)
    }
}

fn translate_report_ids(report: &Report, fields: &mut [(u32, String)], ids: &Mutex<WireIdMap>) {
    // A status generated for a cancel/replace belongs to the request's fresh
    // ClOrdID, which is deliberately different from the order snapshot ID.
    let (request, original) = match report {
        Report::Status {
            cl_ord_id,
            orig_cl_ord_id,
            ..
        } => (*cl_ord_id, *orig_cl_ord_id),
        Report::Fill {
            order,
            orig_cl_ord_id,
            ..
        } => (order.id, *orig_cl_ord_id),
    };
    let ids = ids.lock().unwrap();
    for (tag, value) in fields {
        let internal = match *tag {
            codec::tags::CL_ORD_ID => Some(request),
            codec::tags::ORIG_CL_ORD_ID => original,
            _ => None,
        };
        if let Some(wire) = internal.and_then(|id| ids.wire_for(id)) {
            value.clear();
            value.push_str(wire);
        }
    }
}

fn writer_loop(
    mut state: WriterState,
    rx: Receiver<OutMsg>,
    idle: Duration,
    failed: Arc<std::sync::atomic::AtomicBool>,
) {
    loop {
        if failed.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let out = match rx.recv_timeout(idle) {
            Ok(out) => out,
            Err(RecvTimeoutError::Timeout) => OutMsg::Message {
                msg_type: msg_type::HEARTBEAT,
                fields: vec![],
            },
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let close_after_write = matches!(out, OutMsg::LogoutAndShutdown { .. });
        let previous = state.seq;
        let bytes = match out {
            OutMsg::Shutdown => break,
            OutMsg::LogoutAndShutdown { fields } => state.frame(msg_type::LOGOUT, &fields),
            OutMsg::GapFill { begin_seq, end_seq } => {
                let begin_seq = begin_seq.max(1);
                let effective_end = if end_seq == 0 {
                    state.seq
                } else {
                    end_seq.min(state.seq)
                };
                if begin_seq > effective_end {
                    continue;
                }
                let new_seq = effective_end.saturating_add(1);
                state.log.event(&format!(
                    "Sent SequenceReset FROM: {} TO: {}",
                    begin_seq, new_seq
                ));
                state.seq = state.seq.max(effective_end);
                frame::frame_gap_fill(
                    &state.begin_string,
                    msg_type::SEQUENCE_RESET,
                    begin_seq,
                    &state.sender_comp_id,
                    &state.target_comp_id,
                    &[
                        (codec::tags::NEW_SEQ_NO, new_seq.to_string()),
                        (codec::tags::GAP_FILL_FLAG, "Y".to_string()),
                    ],
                )
            }
            OutMsg::Message { msg_type, fields } => state.frame(msg_type, &fields),
            OutMsg::Report(report) => {
                let mut fields = codec::build_execution_report(&report);
                if let Some(ids) = &state.wire_ids {
                    translate_report_ids(&report, &mut fields, ids);
                }
                state.frame(msg_type::EXECUTION_REPORT, &fields)
            }
        };
        // Reserve before writing to TCP so a peer can never see a number
        // that will be reused after process exit. GapFill reuses old numbers.
        if let Some(store) = &state.store {
            if state.seq != previous {
                if let Err(e) = store.sent(state.seq) {
                    log::error!("cannot save outgoing FIX sequence: {e}");
                    break;
                }
            }
        }
        state.log.outgoing_frame(&bytes);
        if state.stream.write_all(&bytes).is_err() {
            break;
        }
        if close_after_write {
            break;
        }
    }
    // Wake the reader on a write failure. The connection owner closes the
    // write side after saving the cursors and releasing the session ID.
    let _ = state.stream.shutdown(std::net::Shutdown::Read);
}

// ---------- acceptor (exchange side) ----------

#[derive(Clone)]
pub struct AcceptorConfig {
    pub sequence_dir: std::path::PathBuf,
    pub port: u16,
    pub sender_comp_id: String,
    pub begin_string: String,
    pub log: LogConfig,
    /// engine-level admission (ADR-0006): quickfix's default model only
    /// accepts declared sessions; DynamicSessions=Y restores accept-all
    pub admission: Admission,
    pub session_logs: HashMap<String, LogConfig>,
}

/// which client CompIDs may log on
#[derive(Clone, Debug)]
pub enum Admission {
    /// any CompID (DynamicSessions=Y)
    Dynamic,
    /// only these client CompIDs (the declared session table)
    Declared(Vec<String>),
}

fn client_admitted(admission: &Admission, client_comp_id: &str) -> bool {
    match admission {
        Admission::Dynamic => true,
        Admission::Declared(targets) => targets.iter().any(|t| t == client_comp_id),
    }
}

/// quickfixgo peerTimer semantics (session.go:567): probe the peer after
/// 1.2x HeartBtInt of silence, disconnect after 2.4x
fn peer_timeouts(heart_bt_int: u32) -> (Duration, Duration) {
    let heart = Duration::from_secs(heart_bt_int.max(1) as u64);
    (heart.mul_f64(1.2), heart.mul_f64(2.4))
}

const SUPPORTED_BEGIN_STRING: &str = "FIX.4.2";
const LOGON_READ_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_POLL: Duration = Duration::from_millis(500);
const MAX_QUEUED_MESSAGES: usize = 4096;

#[derive(Default)]
struct SequenceState {
    expected: u64,
    queued: BTreeMap<u64, frame::FixMessage>,
    resend_from: Option<u64>,
}

impl SequenceState {
    fn new(expected: u64) -> Self {
        Self {
            expected,
            ..Self::default()
        }
    }

    fn is_duplicate(msg: &frame::FixMessage) -> bool {
        matches!(msg.get(43), Some("Y"))
    }

    /// Validate and classify an incoming message. High sequence messages are
    /// retained until the missing range is recovered; low sequence duplicates
    /// are accepted only when PossDupFlag=Y and are never replayed to the
    /// application.
    fn classify(&mut self, msg: frame::FixMessage, seq: u64) -> Result<SequenceAction, String> {
        if msg.msg_type() == Some(msg_type::SEQUENCE_RESET) {
            let new_seq = parse_required_u64(&msg, 36)?;
            if msg.get(123) != Some("Y")
                || (seq < self.expected && new_seq > self.expected && Self::is_duplicate(&msg))
            {
                return Ok(SequenceAction::Ready(msg));
            }
        }
        if seq < self.expected {
            if Self::is_duplicate(&msg) {
                return Ok(SequenceAction::Duplicate);
            }
            return Err(format!(
                "MsgSeqNum too low, expecting {} but received {}",
                self.expected, seq
            ));
        }
        if seq > self.expected {
            if self.queued.len() >= MAX_QUEUED_MESSAGES {
                return Err("too many queued messages while recovering sequence gap".to_string());
            }
            self.queued.entry(seq).or_insert(msg);
            let request = if self.resend_from.is_none() {
                self.resend_from = Some(self.expected);
                Some(self.expected)
            } else {
                None
            };
            return Ok(SequenceAction::Gap {
                request_from: request,
            });
        }
        Ok(SequenceAction::Ready(msg))
    }

    /// Advance the inbound sequence for a message whose sequence is exactly
    /// `expected`. SequenceReset-GapFill jumps directly to NewSeqNo and does
    /// not consume the sequence range one-by-one.
    fn advance(&mut self, msg: &frame::FixMessage, seq: u64) -> Result<(), String> {
        if seq != self.expected && msg.msg_type() != Some(msg_type::SEQUENCE_RESET) {
            return Err(format!(
                "internal sequence mismatch: expected {}, got {}",
                self.expected, seq
            ));
        }
        if msg.msg_type() == Some(msg_type::SEQUENCE_RESET) {
            let new_seq = parse_required_u64(msg, codec::tags::NEW_SEQ_NO)?;
            if new_seq <= self.expected {
                return Err(format!(
                    "SequenceReset NewSeqNo {} is not above {}",
                    new_seq, self.expected
                ));
            }
            self.expected = new_seq;
            self.queued = self.queued.split_off(&new_seq);
        } else {
            self.expected = self.expected.saturating_add(1);
        }
        if self.resend_from.is_some_and(|from| self.expected > from) {
            self.resend_from = None;
        }
        Ok(())
    }

    fn take_ready(&mut self) -> Option<frame::FixMessage> {
        self.queued.remove(&self.expected)
    }
}

enum SequenceAction {
    Ready(frame::FixMessage),
    Gap { request_from: Option<u64> },
    Duplicate,
}

fn parse_required_u64(msg: &frame::FixMessage, tag: u32) -> Result<u64, String> {
    let value = msg
        .get(tag)
        .ok_or_else(|| format!("missing required tag {}", tag))?;
    parse_positive(value, tag)
}

fn parse_positive(value: &str, tag: u32) -> Result<u64, String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|_| format!("tag {} is not a valid positive integer", tag))?;
    if parsed == 0 {
        return Err(format!("tag {} must be positive", tag));
    }
    Ok(parsed)
}

fn parse_required_text(msg: &frame::FixMessage, tag: u32) -> Result<&str, String> {
    let value = msg
        .get(tag)
        .ok_or_else(|| format!("missing required tag {}", tag))?;
    if value.is_empty() {
        return Err(format!("tag {} must not be empty", tag));
    }
    Ok(value)
}

fn parse_fix_timestamp(value: &str, tag: u32) -> Result<chrono::NaiveDateTime, String> {
    let format = match value.len() {
        17 => "%Y%m%d-%H:%M:%S",
        21 => "%Y%m%d-%H:%M:%S%.3f",
        _ => return Err(format!("tag {} has invalid FIX timestamp length", tag)),
    };
    chrono::NaiveDateTime::parse_from_str(value, format)
        .map_err(|_| format!("tag {} is not a valid FIX timestamp", tag))
}

fn validate_session_fields(msg: &frame::FixMessage) -> Result<&str, String> {
    let seq = validate_unique_header_tag(msg, 34)?;
    let sending_time = parse_fix_timestamp(validate_unique_header_tag(msg, 52)?, 52)?;
    match msg.get(43) {
        None | Some("N") => {}
        Some("Y") => {
            let original = parse_fix_timestamp(parse_required_text(msg, 122)?, 122)?;
            if original > sending_time {
                return Err("OrigSendingTime(122) is after SendingTime(52)".to_string());
            }
        }
        Some(other) => return Err(format!("PossDupFlag(43) must be Y or N, got {}", other)),
    }
    Ok(seq)
}

fn validate_unique_header_tag(msg: &frame::FixMessage, tag: u32) -> Result<&str, String> {
    let mut values = msg
        .fields
        .iter()
        .filter(|(field, _)| *field == tag)
        .map(|(_, value)| value.as_str());
    let value = values
        .next()
        .ok_or_else(|| format!("missing required tag {}", tag))?;
    if values.next().is_some() {
        return Err(format!("duplicate required header tag {}", tag));
    }
    if value.is_empty() {
        return Err(format!("tag {} must not be empty", tag));
    }
    Ok(value)
}

fn validate_header(
    msg: &frame::FixMessage,
    begin_string: &str,
    expected_sender: &str,
    expected_target: &str,
) -> Result<u64, String> {
    if msg.begin_string != begin_string {
        return Err(format!("unsupported BeginString {}", msg.begin_string));
    }
    validate_unique_header_tag(msg, 35)?;
    let sender = validate_unique_header_tag(msg, 49)?;
    let target = validate_unique_header_tag(msg, 56)?;
    if sender != expected_sender || target != expected_target {
        return Err(format!(
            "CompID mismatch: expected {} -> {}, received {} -> {}",
            expected_sender, expected_target, sender, target
        ));
    }
    parse_positive(validate_session_fields(msg)?, 34)
}

fn validate_logon(
    msg: &frame::FixMessage,
    cfg: &AcceptorConfig,
) -> Result<(String, u32, u64), String> {
    if msg.begin_string != cfg.begin_string {
        return Err(format!("unsupported BeginString {}", msg.begin_string));
    }
    if msg.msg_type() != Some(msg_type::LOGON) {
        return Err("first message was not a Logon".to_string());
    }
    let sender = validate_unique_header_tag(msg, 49)?;
    let target = validate_unique_header_tag(msg, 56)?;
    if target != cfg.sender_comp_id {
        return Err(format!("logon for unknown target {}", target));
    }
    let seq = validate_session_fields(msg)?;
    if parse_required_text(msg, codec::tags::ENCRYPT_METHOD)? != "0" {
        return Err("only EncryptMethod=0 is supported".to_string());
    }
    let heart = parse_required_u64(msg, codec::tags::HEART_BT_INT)?;
    if heart > u32::MAX as u64 {
        return Err("HeartBtInt is too large".to_string());
    }
    Ok((sender.to_string(), heart as u32, parse_positive(seq, 34)?))
}

fn parse_resend_range(msg: &frame::FixMessage) -> Result<(u64, u64), String> {
    let begin = parse_required_u64(msg, 7)?;
    let end = msg
        .get(16)
        .ok_or_else(|| "missing required tag 16".to_string())?
        .parse::<u64>()
        .map_err(|_| "tag 16 is not a valid sequence number".to_string())?;
    if end != 0 && end < begin {
        return Err(format!("EndSeqNo {} is below BeginSeqNo {}", end, begin));
    }
    Ok((begin, end))
}

fn request_resend(tx: &Sender<OutMsg>, begin_seq: u64) {
    let _ = tx.send(OutMsg::message(
        msg_type::RESEND_REQUEST,
        vec![(7, begin_seq.to_string()), (16, "0".into())],
    ));
}

type FixReader = frame::FrameReader<BufReader<TcpStream>>;

struct PeerHeader<'a> {
    begin_string: &'a str,
    sender: &'a str,
    target: &'a str,
}

enum ReadEnd {
    Closed,
    Logout(String),
}

struct Received {
    kind: String,
    inbound: Inbound,
    sequence: u64,
}

/// Shared inbound sequencing, heartbeat and wire validation for both roles.
struct SessionReader<'a> {
    store: Option<&'a SequenceStore>,
    wire: FixReader,
    log: &'a SessionLog,
    peer: PeerHeader<'a>,
    sequence: SequenceState,
    last_received: Instant,
    pending_test: Option<(String, Instant)>,
    probe_after: Duration,
    close_after: Duration,
    initiator: bool,
    expect_logon_response: bool,
}

impl<'a> SessionReader<'a> {
    fn new(
        wire: FixReader,
        log: &'a SessionLog,
        peer: PeerHeader<'a>,
        sequence: SequenceState,
        heart: u32,
        initiator: bool,
    ) -> Self {
        let (probe_after, close_after) = peer_timeouts(heart);
        Self {
            store: None,
            wire,
            log,
            peer,
            sequence,
            last_received: Instant::now(),
            pending_test: None,
            probe_after,
            close_after,
            initiator,
            expect_logon_response: initiator,
        }
    }

    fn save_received(&self) -> Result<(), ReadEnd> {
        if let Some(store) = self.store {
            store.received(self.sequence.expected - 1).map_err(|e| {
                log::error!("cannot save incoming FIX sequence: {e}");
                ReadEnd::Closed
            })?;
        }
        Ok(())
    }

    fn receive(
        &mut self,
        tx: &Sender<OutMsg>,
        allow_probe: impl FnOnce() -> bool,
    ) -> Result<Option<Received>, ReadEnd> {
        if self
            .pending_test
            .as_ref()
            .is_some_and(|(_, deadline)| Instant::now() >= *deadline)
        {
            let reason = if self.initiator {
                "TestRequest timeout"
            } else {
                "TestRequest was not answered"
            };
            return Err(ReadEnd::Logout(reason.into()));
        }
        let msg = if let Some(queued) = self.sequence.take_ready() {
            queued
        } else {
            match self.wire.read_buffered_message() {
                Ok(Some(msg)) => {
                    self.log.incoming(&msg.raw);
                    self.last_received = Instant::now();
                    msg
                }
                Ok(None) => return Err(ReadEnd::Closed),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if self.pending_test.is_none()
                        && self.last_received.elapsed() >= self.probe_after
                        && allow_probe()
                    {
                        let prefix = if self.initiator {
                            "client-probe"
                        } else {
                            "probe"
                        };
                        let id = format!("{prefix}-{}", self.sequence.expected);
                        let _ = tx.send(OutMsg::message(
                            msg_type::TEST_REQUEST,
                            codec::build_test_request(&id),
                        ));
                        self.pending_test = Some((id, Instant::now() + self.close_after));
                    }
                    return Ok(None);
                }
                Err(e) => {
                    self.log.incoming_bytes(self.wire.buffered_bytes());
                    self.log.event(&e.to_string());
                    return Err(ReadEnd::Closed);
                }
            }
        };
        let seq = validate_header(
            &msg,
            self.peer.begin_string,
            self.peer.sender,
            self.peer.target,
        )
        .map_err(ReadEnd::Logout)?;
        if self.expect_logon_response {
            if !matches!(msg.msg_type(), Some(msg_type::LOGON | msg_type::LOGOUT)) {
                return Err(ReadEnd::Logout("expected Logon response".into()));
            }
            self.expect_logon_response = false;
        }
        let msg = match self.sequence.classify(msg, seq).map_err(ReadEnd::Logout)? {
            SequenceAction::Ready(msg) => msg,
            SequenceAction::Duplicate => return Ok(None),
            SequenceAction::Gap { request_from } => {
                if let Some(begin) = request_from {
                    request_resend(tx, begin);
                }
                return Ok(None);
            }
        };
        let inbound = match codec::decode(&msg) {
            Ok(inbound) => inbound,
            Err(reason) => {
                // Rejected messages consume one sequence without applying
                // unvalidated SequenceReset fields to the recovery cursor.
                self.sequence.expected = self.sequence.expected.saturating_add(1);
                self.save_received()?;
                send_session_reject(tx, Some(seq), msg.msg_type(), 5, &reason);
                return Ok(None);
            }
        };
        self.sequence.advance(&msg, seq).map_err(ReadEnd::Logout)?;
        self.save_received()?;
        match inbound {
            Inbound::Heartbeat => {
                if self
                    .pending_test
                    .as_ref()
                    .is_some_and(|(id, _)| msg.get(112) == Some(id))
                {
                    self.pending_test = None;
                }
            }
            Inbound::TestRequest { test_req_id } => {
                let _ = tx.send(OutMsg::message(
                    msg_type::HEARTBEAT,
                    codec::build_heartbeat(Some(&test_req_id)),
                ));
            }
            Inbound::ResendRequest => {
                let (begin_seq, end_seq) = parse_resend_range(&msg).unwrap();
                let _ = tx.send(OutMsg::GapFill { begin_seq, end_seq });
            }
            Inbound::SequenceReset { .. } => {}
            _ => {
                return Ok(Some(Received {
                    // The wire parser requires MsgType as the first body field.
                    kind: msg.fields.into_iter().next().unwrap().1,
                    inbound,
                    sequence: seq,
                }));
            }
        }
        Ok(None)
    }
}

fn valid_component_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.is_ascii()
        && value
            .bytes()
            .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b'=')
}

fn validate_acceptor_config(cfg: &AcceptorConfig) -> std::io::Result<()> {
    if cfg.begin_string != SUPPORTED_BEGIN_STRING {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("only {} is supported", SUPPORTED_BEGIN_STRING),
        ));
    }
    if cfg.port == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "acceptor port must be nonzero",
        ));
    }
    if !valid_component_id(&cfg.sender_comp_id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid acceptor SenderCompID",
        ));
    }
    if let Admission::Declared(targets) = &cfg.admission {
        if targets.is_empty() || targets.iter().any(|target| !valid_component_id(target)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid declared TargetCompID",
            ));
        }
    }
    Ok(())
}

fn validate_initiator_config(cfg: &InitiatorConfig) -> Result<(), String> {
    if !valid_component_id(&cfg.sender_comp_id) || !valid_component_id(&cfg.target_comp_id) {
        return Err("SenderCompID and TargetCompID must be printable ASCII IDs".to_string());
    }
    if cfg.host.is_empty() || cfg.port == 0 {
        return Err("initiator host and port are required".to_string());
    }
    if cfg.heart_bt_int == 0 {
        return Err("HeartBtInt must be greater than zero".to_string());
    }
    Ok(())
}

fn send_session_reject(
    tx: &Sender<OutMsg>,
    seq: Option<u64>,
    rejected_type: Option<&str>,
    reason: u32,
    text: &str,
) {
    let mut fields = Vec::new();
    if let Some(seq) = seq {
        fields.push((45, seq.to_string()));
    }
    if let Some(msg_type) = rejected_type {
        fields.push((372, msg_type.to_string()));
    }
    fields.push((373, reason.to_string()));
    fields.push((58, text.to_string()));
    tx.send(OutMsg::Message {
        msg_type: msg_type::REJECT,
        fields,
    })
    .ok();
}

fn send_message_reject(tx: &Sender<OutMsg>, seq: Option<u64>, rejected_type: &str, text: &str) {
    send_session_reject(tx, seq, Some(rejected_type), 11, text);
}

fn send_session_logout(tx: &Sender<OutMsg>, text: &str) {
    tx.send(OutMsg::Message {
        msg_type: msg_type::LOGOUT,
        fields: vec![(codec::tags::TEXT, text.to_string())],
    })
    .ok();
}

fn send_business_reject(
    tx: &Sender<OutMsg>,
    seq: Option<u64>,
    rejected_type: &str,
    reason: u32,
    text: &str,
) {
    let mut fields = vec![
        (372, rejected_type.to_string()),
        (380, reason.to_string()),
        (58, text.to_string()),
    ];
    if let Some(seq) = seq {
        fields.insert(0, (45, seq.to_string()));
    }
    tx.send(OutMsg::Message {
        msg_type: msg_type::BUSINESS_MESSAGE_REJECT,
        fields,
    })
    .ok();
}

fn send_cancel_reject(
    tx: &Sender<OutMsg>,
    cl_ord_id: &str,
    orig_cl_ord_id: &str,
    response_to: &str,
    order: Option<&crate::core::order::Order>,
    reason: &str,
) {
    tx.send(OutMsg::Message {
        msg_type: msg_type::ORDER_CANCEL_REJECT,
        fields: vec![
            (
                37,
                order
                    .map(|o| o.exchange_id.clone())
                    .unwrap_or_else(|| "NONE".into()),
            ),
            (codec::tags::CL_ORD_ID, cl_ord_id.to_string()),
            (codec::tags::ORIG_CL_ORD_ID, orig_cl_ord_id.to_string()),
            (434, response_to.to_string()),
            (102, if order.is_some() { "0" } else { "1" }.to_string()),
            (
                codec::tags::ORD_STATUS,
                order
                    .map(|o| codec::ord_status_to_fix(o.state))
                    .unwrap_or("8")
                    .to_string(),
            ),
            (codec::tags::TEXT, reason.to_string()),
        ],
    })
    .ok();
}

fn rejected_execution_fields(
    cl_ord_id: &str,
    symbol: &str,
    side: Side,
    order_type: OrderType,
    price: Decimal,
    quantity: Decimal,
    reason: &str,
) -> Vec<(u32, String)> {
    static NEXT_REJECT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let exec_id = format!(
        "REJ-{}",
        NEXT_REJECT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    vec![
        (codec::tags::ORDER_ID, "0".to_string()),
        (codec::tags::EXEC_ID, exec_id),
        (codec::tags::EXEC_TRANS_TYPE, "0".to_string()),
        (codec::tags::EXEC_TYPE, "8".to_string()),
        (codec::tags::ORD_STATUS, "8".to_string()),
        (codec::tags::SIDE, codec::side_to_fix(side).to_string()),
        (codec::tags::ORDER_QTY, codec::fix_decimal(quantity)),
        (
            codec::tags::ORD_TYPE,
            if order_type == OrderType::Market {
                "1"
            } else {
                "2"
            }
            .to_string(),
        ),
        (codec::tags::LEAVES_QTY, "0".to_string()),
        (codec::tags::CUM_QTY, "0".to_string()),
        (codec::tags::PRICE, codec::fix_decimal(price)),
        (codec::tags::CL_ORD_ID, cl_ord_id.to_string()),
        (codec::tags::SYMBOL, symbol.to_string()),
        (codec::tags::TEXT, reason.to_string()),
        (codec::tags::TRANSACT_TIME, frame::utc_timestamp()),
        (6, "0".into()),
    ]
}

/// blocking accept loop; spawn this on its own thread
pub fn run_acceptor(engine: Arc<Mutex<Engine>>, cfg: AcceptorConfig) -> std::io::Result<()> {
    let listener = bind_acceptor(&cfg)?;
    run_acceptor_on(engine, cfg, listener)
}

/// Validate and bind before other services are exposed or readiness published.
pub fn bind_acceptor(cfg: &AcceptorConfig) -> std::io::Result<TcpListener> {
    bind_acceptor_on(cfg, Ipv4Addr::UNSPECIFIED.into())
}

pub fn bind_acceptor_on(cfg: &AcceptorConfig, ip: IpAddr) -> std::io::Result<TcpListener> {
    validate_acceptor_config(cfg)?;
    TcpListener::bind((ip, cfg.port))
}

/// Run an already-bound listener so startup can coordinate REST/FIX readiness.
pub fn run_acceptor_on(
    engine: Arc<Mutex<Engine>>,
    cfg: AcceptorConfig,
    listener: TcpListener,
) -> std::io::Result<()> {
    log::info!("FIX acceptor listening on port {}", cfg.port);
    let cfg = Arc::new(cfg);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let engine = Arc::clone(&engine);
                let cfg = cfg.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle_acceptor_connection(stream, engine, cfg) {
                        log::warn!("connection ended: {}", e);
                    }
                });
            }
            Err(e) => log::warn!("accept failed: {}", e),
        }
    }
    Ok(())
}

fn handle_acceptor_connection(
    mut stream: TcpStream,
    engine: Arc<Mutex<Engine>>,
    cfg: Arc<AcceptorConfig>,
) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(LOGON_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(LOGON_READ_TIMEOUT))?;
    let mut reader = frame::FrameReader::new(BufReader::new(stream.try_clone()?));
    let logon = match reader.read_buffered_message()? {
        Some(m) => m,
        None => return Ok(()),
    };
    let (client, heart, logon_seq) =
        match validate_logon(&logon, &cfg).and_then(|v| codec::decode(&logon).map(|_| v)) {
            Ok(v) => v,
            Err(e) => {
                if let Some(peer) = logon.get(49).filter(|s| valid_component_id(s)) {
                    let _ = stream.write_all(&frame::frame(
                        "FIX.4.2",
                        "5",
                        1,
                        &cfg.sender_comp_id,
                        peer,
                        &[(58, e)],
                    ));
                }
                return Ok(());
            }
        };
    let direct_logout = |stream: &mut TcpStream, reason: &str| {
        let _ = stream.write_all(&frame::frame(
            "FIX.4.2",
            "5",
            1,
            &cfg.sender_comp_id,
            &client,
            &[(58, reason.into())],
        ));
    };
    if !client_admitted(&cfg.admission, &client) {
        direct_logout(&mut stream, "session not declared");
        return Ok(());
    }
    if logon.get(141) == Some("Y") && logon_seq != 1 {
        direct_logout(&mut stream, "reset Logon must have sequence 1");
        return Ok(());
    }
    let session_id = format!("{}:{}->{}", cfg.begin_string, cfg.sender_comp_id, client);
    // Preserve fresh-session compatibility for 34=1 without tag 141.
    let resume = logon_seq > 1 || logon.get(141) == Some("N");
    let Some((store, cursors)) = SequenceStore::open(
        &cfg.sequence_dir,
        &cfg.begin_string,
        &cfg.sender_comp_id,
        &client,
        resume,
    )?
    else {
        direct_logout(&mut stream, "session already active");
        return Ok(());
    };
    let store = Arc::new(store);
    let expected = cursors.received.saturating_add(1);
    if logon_seq < expected {
        let seq = cursors.sent.saturating_add(1);
        store.sent(seq)?;
        let reason = format!("MsgSeqNum too low, expecting {expected} but received {logon_seq}");
        stream.write_all(&frame::frame(
            &cfg.begin_string,
            msg_type::LOGOUT,
            seq,
            &cfg.sender_comp_id,
            &client,
            &[(58, reason)],
        ))?;
        return Ok(());
    }
    let log_config = cfg.session_logs.get(&client).unwrap_or(&cfg.log);
    let session_log = if log_config.enabled {
        SessionLog::new(
            &log_config.dir,
            &cfg.begin_string,
            &cfg.sender_comp_id,
            &client,
        )?
    } else {
        SessionLog::disabled()
    };
    session_log.incoming(&logon.raw);
    session_log.event("Received logon request");
    // Set the timeout on the actual reading handle. Updating a previously
    // cloned control handle does not update SO_RCVTIMEO on all platforms.
    // Retain this BufReader across Logon so any prefetched next frame survives.
    reader
        .get_ref()
        .get_ref()
        .set_read_timeout(Some(SOCKET_POLL))?;
    let ids = Arc::new(Mutex::new(WireIdMap::new()));
    let (tx, rx) = mpsc::channel();
    if logon_seq == expected {
        store.received(logon_seq)?;
    }
    let writer_state = WriterState {
        stream: stream.try_clone()?,
        begin_string: cfg.begin_string.clone(),
        sender_comp_id: cfg.sender_comp_id.clone(),
        target_comp_id: client.clone(),
        seq: cursors.sent,
        log: session_log.clone(),
        store: Some(store.clone()),
        wire_ids: Some(ids.clone()),
    };
    let failed = tx.failure_flag();
    let writer = std::thread::spawn(move || {
        writer_loop(writer_state, rx, Duration::from_secs(heart as u64), failed)
    });
    let mut ack = codec::build_logon(heart);
    if logon.get(141) == Some("Y") {
        ack.push((141, "Y".into()));
    }
    let _ = tx.send(OutMsg::message(msg_type::LOGON, ack));
    let instruments = {
        let engine = engine.lock().unwrap();
        engine
            .all_symbols()
            .into_iter()
            .map(|symbol| {
                let id = engine.instrument_by_symbol(&symbol).unwrap().id;
                (symbol, id)
            })
            .collect::<Vec<_>>()
    };
    for (symbol, id) in &instruments {
        let mut fields = codec::build_security_definition("bootstrap", symbol, *id);
        fields.iter_mut().find(|(t, _)| *t == 393).unwrap().1 = instruments.len().to_string();
        let _ = tx.send(OutMsg::message(msg_type::SECURITY_DEFINITION, fields));
    }
    let mut sequence = SequenceState::new(expected);
    if logon_seq > expected {
        sequence.queued.insert(logon_seq, logon);
        sequence.resend_from = Some(expected);
        request_resend(&tx, expected);
    } else {
        sequence.expected = expected.saturating_add(1);
    }
    // Establish the Logon/bootstrap output order before exposing this session
    // as a report destination. All later application events use this mailbox.
    engine
        .lock()
        .unwrap()
        .register_session_sink(&session_id, FixReportSink(tx.clone()));
    let mut reader = SessionReader::new(
        reader,
        &session_log,
        PeerHeader {
            begin_string: &cfg.begin_string,
            sender: &client,
            target: &cfg.sender_comp_id,
        },
        sequence,
        heart,
        false,
    );
    reader.store = Some(&store);
    let mut logout_fields = None;
    // Book failures carry a more specific cause than queue overflow.
    let mut book_fault: Option<String> = None;
    loop {
        if tx.failed() {
            let reason = book_fault
                .take()
                .unwrap_or_else(|| "Outbound queue overflow/disconnected".to_string());
            session_log.event(&format!("{reason}; closing session"));
            let _ = stream.shutdown(std::net::Shutdown::Both);
            break;
        }
        engine.lock().unwrap().expire_day_orders();
        let Received {
            kind,
            inbound,
            sequence,
        } = match reader.receive(&tx, || true) {
            Ok(Some(received)) => received,
            Ok(None) => continue,
            Err(ReadEnd::Closed) => break,
            Err(ReadEnd::Logout(reason)) => {
                logout_fields = Some(vec![(58, reason)]);
                break;
            }
        };
        match inbound {
            Inbound::Logout => {
                logout_fields = Some(vec![]);
                break;
            }
            Inbound::Logon { .. } if logon_seq > expected && sequence == logon_seq => {}
            Inbound::SessionReject { reason } | Inbound::BusinessReject { reason } => {
                session_log.event(&reason)
            }
            Inbound::Unsupported(kind) => {
                if matches!(kind.as_str(), "c" | "H" | "V" | "R" | "a" | "e" | "g") {
                    send_business_reject(
                        &tx,
                        Some(sequence),
                        &kind,
                        3,
                        "message not supported by this profile",
                    );
                } else {
                    send_message_reject(
                        &tx,
                        Some(sequence),
                        &kind,
                        "invalid or unsupported MsgType",
                    );
                }
            }
            inbound @ (Inbound::NewOrderSingle { .. }
            | Inbound::CancelRequest { .. }
            | Inbound::CancelReplace { .. }
            | Inbound::MassQuote { .. }) => {
                if let Some(fault) =
                    handle_business(&mut engine.lock().unwrap(), &session_id, &tx, inbound, &ids)
                {
                    book_fault = Some(fault);
                }
            }
            _ => send_business_reject(
                &tx,
                Some(sequence),
                &kind,
                3,
                "message not accepted in this direction",
            ),
        }
    }
    {
        let mut engine = engine.lock().unwrap();
        engine.session_disconnect(&session_id);
        // The same serialization boundary orders earlier committed reports
        // before Logout and prevents new reports targeting a closing session.
        if let Some(fields) = logout_fields {
            let _ = tx.send(OutMsg::LogoutAndShutdown { fields });
        } else {
            let _ = tx.send(OutMsg::Shutdown);
        }
    }
    writer
        .join()
        .map_err(|_| std::io::Error::other("FIX writer panicked"))?;
    drop(store);
    session_log.event("Disconnected");
    Ok(())
}

/// Convert an engine error for the business-reject path. A book invariant
/// violation fails the connection instead: the flag makes the reader loop
/// close the session and the returned string is only used for the fault
/// log, never as a business reject. (tiered plan §3.5)
fn propagate_engine_fault(tx: &Sender<OutMsg>, error: EngineError) -> String {
    if let EngineError::BookInvariantViolation(context) = &error {
        tx.failure_flag().store(true, Ordering::Release);
        format!("internal book fault: {context}")
    } else {
        error.to_string()
    }
}

fn handle_business(
    engine: &mut Engine,
    session: &str,
    tx: &Sender<OutMsg>,
    inbound: Inbound,
    ids: &Mutex<WireIdMap>,
) -> Option<String> {
    match inbound {
        Inbound::NewOrderSingle {
            cl_ord_id,
            symbol,
            side,
            order_type,
            price,
            quantity,
        } => {
            let result = (|| {
                let id = ids.lock().unwrap().fresh(&cl_ord_id)?;
                let instrument_id = engine
                    .instrument_by_symbol(&symbol)
                    .ok_or("unknown symbol")?
                    .id;
                engine
                    .create_order(
                        session,
                        NewOrder {
                            id,
                            instrument_id,
                            side,
                            order_type,
                            price,
                            quantity,
                        },
                    )
                    .map_err(|e| propagate_engine_fault(tx, e))?;
                Ok::<(), String>(())
            })();
            if let Err(e) = result {
                if tx.failed() {
                    // invariant fault already flagged: no business reject
                    return Some(e);
                }
                let fields = rejected_execution_fields(
                    &cl_ord_id, &symbol, side, order_type, price, quantity, &e,
                );
                let _ = tx.send(OutMsg::message(msg_type::EXECUTION_REPORT, fields));
            }
        }
        inbound @ (Inbound::CancelRequest { .. } | Inbound::CancelReplace { .. }) => {
            let (cl_ord_id, orig_cl_ord_id, symbol, side, replacement) = match inbound {
                Inbound::CancelRequest {
                    cl_ord_id,
                    orig_cl_ord_id,
                    symbol,
                    side,
                } => (cl_ord_id, orig_cl_ord_id, symbol, side, None),
                Inbound::CancelReplace {
                    cl_ord_id,
                    orig_cl_ord_id,
                    symbol,
                    side,
                    order_type,
                    price,
                    quantity,
                } => (
                    cl_ord_id,
                    orig_cl_ord_id,
                    symbol,
                    side,
                    Some((order_type, price, quantity)),
                ),
                _ => unreachable!(),
            };
            let (request, original) = {
                let mut ids = ids.lock().unwrap();
                let request = ids.fresh(&cl_ord_id);
                (
                    request,
                    ids.wire_to_internal.get(orig_cl_ord_id.as_str()).copied(),
                )
            };
            let result = (|| {
                let request = request?;
                let original = original.ok_or("unknown original ClOrdID")?;
                let order = engine.order(session, original).ok_or("unknown order")?;
                let instrument = engine
                    .instrument_by_symbol(&symbol)
                    .ok_or("unknown symbol")?;
                if order.side != side || order.instrument_id != instrument.id {
                    return Err("symbol/side differs from original order".into());
                }
                match replacement {
                    Some((order_type, price, quantity)) => engine.modify_order_with_type(
                        session, original, request, order_type, price, quantity,
                    ),
                    None => engine.cancel_order_with_id(session, original, request),
                }
                .map_err(|e| propagate_engine_fault(tx, e))
            })();
            if let Err(e) = result {
                if tx.failed() {
                    return Some(e);
                }
                send_cancel_reject(
                    tx,
                    &cl_ord_id,
                    &orig_cl_ord_id,
                    if replacement.is_some() { "2" } else { "1" },
                    original.and_then(|id| engine.order(session, id)),
                    &e,
                );
            }
        }
        Inbound::MassQuote {
            quote_id,
            response_level,
            symbol,
            bid_px,
            bid_qty,
            offer_px,
            offer_qty,
        } => {
            let result = engine
                .instrument_by_symbol(&symbol)
                .map(|i| i.id)
                .ok_or_else(|| "unknown symbol".to_string())
                .and_then(|id| {
                    engine
                        .quote(session, id, bid_px, bid_qty, offer_px, offer_qty)
                        .map_err(|e| e.to_string())
                });
            if response_level == 2 || (response_level == 1 && result.is_err()) {
                let mut fields = codec::build_mass_quote_ack(&quote_id);
                if let Err(e) = result {
                    fields.iter_mut().find(|(t, _)| *t == 297).unwrap().1 = "5".into();
                    fields.push((300, "8".into()));
                    fields.push((58, e));
                }
                let _ = tx.send(OutMsg::Message {
                    msg_type: "b",
                    fields,
                });
            }
        }
        _ => {}
    }
    None
}

// ---------- initiator (client side) ----------

/// client-side view of an order, tracked by the initiator and handed to
/// callbacks
#[derive(Clone, Debug)]
pub struct OrderView {
    pub id: OrderId,
    pub exchange_id: String,
    pub symbol: String,
    pub side: Side,
    pub price: Decimal,
    pub quantity: Decimal,
    pub remaining: Decimal,
    pub state: OrderState,
}

#[derive(Clone, Debug)]
pub struct FillView {
    pub is_quote: bool,
    pub order_id: Option<OrderId>,
    pub exchange_id: String,
    pub symbol: String,
    pub side: Side,
    pub price: Decimal,
    pub quantity: Decimal,
}

pub trait Callback: Send {
    fn on_instrument(&mut self, _instrument: &Instrument) {}
    fn on_order_status(&mut self, _order: &OrderView) {}
    fn on_fill(&mut self, _fill: &FillView) {}
}

struct InitiatorShared {
    logged_in: Signal,
    connected: Signal,
    logout_requested: Signal,
    logged_out: Signal,
    callback: Mutex<Box<dyn Callback + Send>>,
    orders: Mutex<HashMap<OrderId, OrderView>>,
    instruments: Mutex<crate::core::instrument::InstrumentMap>,
    log: SessionLog,
}

pub struct InitiatorConfig {
    pub sender_comp_id: String,
    pub target_comp_id: String,
    pub host: String,
    pub port: u16,
    pub heart_bt_int: u32,
    pub log: LogConfig,
}

pub struct Initiator {
    shared: Arc<InitiatorShared>,
    cmd_tx: Sender<OutMsg>,
    next_order: Mutex<i32>,
    control: TcpStream,
    reader_thread: Option<std::thread::JoinHandle<()>>,
    writer_thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Debug)]
pub enum ConnectError {
    Io(std::io::Error),
    Timeout,
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::Io(e) => write!(f, "{}", e),
            ConnectError::Timeout => write!(f, "connection failed"),
        }
    }
}

impl Initiator {
    /// Connect using the supported fresh-session / non-persistent profile.
    pub fn connect(
        cfg: InitiatorConfig,
        callback: Box<dyn Callback + Send>,
    ) -> Result<Initiator, ConnectError> {
        validate_initiator_config(&cfg).map_err(|e| {
            ConnectError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
        })?;
        let log = if cfg.log.enabled {
            SessionLog::new(
                &cfg.log.dir,
                "FIX.4.2",
                &cfg.sender_comp_id,
                &cfg.target_comp_id,
            )
            .map_err(ConnectError::Io)?
        } else {
            SessionLog::disabled()
        };
        let stream = TcpStream::connect((cfg.host.as_str(), cfg.port)).map_err(ConnectError::Io)?;
        stream.set_nodelay(true).map_err(ConnectError::Io)?;
        stream
            .set_write_timeout(Some(LOGON_READ_TIMEOUT))
            .map_err(ConnectError::Io)?;
        let read_stream = stream.try_clone().map_err(ConnectError::Io)?;
        read_stream
            .set_read_timeout(Some(SOCKET_POLL))
            .map_err(ConnectError::Io)?;
        let reader = frame::FrameReader::new(BufReader::new(read_stream));
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(InitiatorShared {
            logged_in: Signal::new(),
            connected: Signal::new(),
            logout_requested: Signal::new(),
            logged_out: Signal::new(),
            callback: Mutex::new(callback),
            orders: Mutex::new(HashMap::new()),
            instruments: Mutex::new(crate::core::instrument::InstrumentMap::new()),
            log: log.clone(),
        });
        shared.connected.set();
        let writer_state = WriterState {
            stream: stream.try_clone().map_err(ConnectError::Io)?,
            begin_string: "FIX.4.2".into(),
            sender_comp_id: cfg.sender_comp_id.clone(),
            target_comp_id: cfg.target_comp_id.clone(),
            seq: 0,
            log,
            store: None,
            wire_ids: None,
        };
        let heart = cfg.heart_bt_int;
        let failed = tx.failure_flag();
        let writer_thread = std::thread::spawn(move || {
            writer_loop(writer_state, rx, Duration::from_secs(heart as u64), failed);
        });
        let reader_shared = shared.clone();
        let reader_tx = tx.clone();
        let reader_thread =
            std::thread::spawn(move || initiator_reader(reader, reader_shared, reader_tx, cfg));
        let _ = tx.send(OutMsg::message(msg_type::LOGON, codec::build_logon(heart)));
        let mut initiator = Initiator {
            shared,
            cmd_tx: tx,
            next_order: Mutex::new(0),
            control: stream,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
        };
        if !initiator.shared.logged_in.wait_for(LOGON_READ_TIMEOUT) {
            initiator.stop_threads();
            return Err(ConnectError::Timeout);
        }
        Ok(initiator)
    }

    fn stop_threads(&mut self) {
        let _ = self.cmd_tx.send(OutMsg::Shutdown);
        let _ = self.control.shutdown(std::net::Shutdown::Both);
        for handle in [self.reader_thread.take(), self.writer_thread.take()]
            .into_iter()
            .flatten()
        {
            let _ = handle.join();
        }
        self.shared.connected.reset();
        self.shared.logged_in.reset();
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.get()
    }

    /// look up a downloaded instrument's numeric id
    pub fn instrument_id(&self, symbol: &str) -> Option<i64> {
        self.shared
            .instruments
            .lock()
            .unwrap()
            .get_by_symbol(symbol)
            .map(|i| i.id)
    }

    /// Wait for the peer's Logout; close only after its response or deadline.
    pub fn disconnect(&mut self) {
        if self.shared.connected.get() && !self.shared.logout_requested.get() {
            self.shared.logout_requested.set();
            let _ = self.cmd_tx.send(OutMsg::message(msg_type::LOGOUT, vec![]));
            self.shared.logged_out.wait_for(LOGON_READ_TIMEOUT);
        }
        self.stop_threads();
    }

    fn require_connected(&self) -> Result<(), ()> {
        if self.shared.logged_in.get() {
            Ok(())
        } else {
            Err(())
        }
    }

    fn allocate_order_id(&self) -> OrderId {
        let mut next = self.next_order.lock().unwrap();
        *next += 1;
        *next
    }

    fn order_terms(&self, id: OrderId) -> Result<(String, Side), ()> {
        let orders = self.shared.orders.lock().unwrap();
        let record = orders.get(&id).ok_or(())?;
        Ok((record.symbol.clone(), record.side))
    }

    fn record_order(
        &self,
        id: OrderId,
        symbol: &str,
        side: Side,
        price: Decimal,
        quantity: Decimal,
    ) {
        self.shared.orders.lock().unwrap().insert(
            id,
            OrderView {
                id,
                exchange_id: String::new(),
                symbol: symbol.to_string(),
                side,
                price,
                quantity,
                remaining: quantity,
                state: OrderState::New,
            },
        );
    }

    fn send(&self, kind: &'static str, fields: Vec<(u32, String)>) -> Result<(), ()> {
        self.cmd_tx
            .send(OutMsg::message(kind, fields))
            .map_err(|_| ())
    }

    pub fn create_order(
        &self,
        symbol: &str,
        side: Side,
        order_type: OrderType,
        price: Decimal,
        quantity: Decimal,
    ) -> Result<OrderId, ()> {
        self.require_connected()?;
        let id = self.allocate_order_id();
        self.record_order(id, symbol, side, price, quantity);
        let fields = codec::build_new_order_single(
            codec::OrderIdForWire(id.to_string()),
            symbol,
            side,
            order_type,
            price,
            quantity,
        );
        self.send(msg_type::NEW_ORDER_SINGLE, fields)?;
        Ok(id)
    }

    pub fn modify_order(&self, id: OrderId, price: Decimal, quantity: Decimal) -> Result<(), ()> {
        self.require_connected()?;
        let (symbol, side) = self.order_terms(id)?;
        // The replacement uses a fresh ClOrdID and can receive its own reports.
        let req_id = self.allocate_order_id();
        self.record_order(req_id, &symbol, side, price, quantity);
        let fields = codec::build_cancel_replace(
            &id.to_string(),
            &req_id.to_string(),
            &symbol,
            side,
            price,
            quantity,
        );
        self.send(msg_type::ORDER_CANCEL_REPLACE_REQUEST, fields)
    }

    pub fn cancel_order(&self, id: OrderId) -> Result<(), ()> {
        self.require_connected()?;
        let (symbol, side) = self.order_terms(id)?;
        let req_id = self.allocate_order_id();
        let fields =
            codec::build_cancel_request(&id.to_string(), &req_id.to_string(), &symbol, side);
        self.send(msg_type::ORDER_CANCEL_REQUEST, fields)
    }

    pub fn quote(
        &self,
        symbol: &str,
        bid_price: Decimal,
        bid_quantity: Decimal,
        ask_price: Decimal,
        ask_quantity: Decimal,
    ) -> Result<(), ()> {
        self.require_connected()?;
        let fields =
            codec::build_mass_quote(symbol, bid_price, bid_quantity, ask_price, ask_quantity);
        self.send(msg_type::MASS_QUOTE, fields)
    }
}

impl Drop for Initiator {
    fn drop(&mut self) {
        self.stop_threads();
    }
}

fn initiator_reader(
    reader: FixReader,
    shared: Arc<InitiatorShared>,
    tx: Sender<OutMsg>,
    cfg: InitiatorConfig,
) {
    let started = Instant::now();
    let mut reader = SessionReader::new(
        reader,
        &shared.log,
        PeerHeader {
            begin_string: SUPPORTED_BEGIN_STRING,
            sender: &cfg.target_comp_id,
            target: &cfg.sender_comp_id,
        },
        SequenceState::new(1),
        cfg.heart_bt_int,
        true,
    );
    let mut logged_on = false;
    loop {
        if tx.failed() || (!logged_on && started.elapsed() >= LOGON_READ_TIMEOUT) {
            break;
        }
        let Received {
            kind,
            inbound,
            sequence,
        } = match reader.receive(&tx, || logged_on && !shared.logout_requested.get()) {
            Ok(Some(received)) => received,
            Ok(None) => continue,
            Err(ReadEnd::Closed) => break,
            Err(ReadEnd::Logout(reason)) => {
                send_session_logout(&tx, &reason);
                break;
            }
        };
        match inbound {
            Inbound::Logon { heart_bt_int } => {
                if logged_on || heart_bt_int != cfg.heart_bt_int {
                    send_session_logout(&tx, "unexpected Logon or HeartBtInt");
                    break;
                }
                logged_on = true;
                shared.logged_in.set();
            }
            Inbound::Logout => {
                if !shared.logout_requested.get() {
                    let _ = tx.send(OutMsg::message(msg_type::LOGOUT, vec![]));
                }
                shared.logged_out.set();
                break;
            }
            Inbound::SecurityDefinition {
                symbol,
                instrument_id,
                ..
            } => {
                let instrument = Instrument::new(instrument_id, &symbol);
                shared.instruments.lock().unwrap().put(instrument.clone());
                shared.callback.lock().unwrap().on_instrument(&instrument);
            }
            Inbound::ExecutionReport(data) => handle_execution_report(&shared, data),
            Inbound::CancelReject {
                cl_ord_id,
                orig_cl_ord_id,
                state,
                reason,
            } => {
                let mut orders = shared.orders.lock().unwrap();
                if let Ok(id) = cl_ord_id.parse::<i32>() {
                    orders.remove(&id);
                }
                let view = orig_cl_ord_id
                    .parse::<i32>()
                    .ok()
                    .and_then(|id| orders.get_mut(&id))
                    .map(|o| {
                        o.state = state;
                        o.clone()
                    });
                drop(orders);
                shared
                    .log
                    .event(&format!("Cancel/replace rejected: {reason}"));
                if let Some(view) = view {
                    shared.callback.lock().unwrap().on_order_status(&view);
                }
            }
            Inbound::BusinessReject { reason } | Inbound::SessionReject { reason } => {
                shared.log.event(&reason)
            }
            Inbound::QuoteAcknowledgement { status, reason, .. } => shared
                .log
                .event(&format!("quote status {status}: {reason}")),
            _ => send_business_reject(
                &tx,
                Some(sequence),
                &kind,
                3,
                "unsupported incoming message",
            ),
        }
    }
    shared.connected.reset();
    shared.logged_in.reset();
    shared.logged_out.set();
    let _ = tx.send(OutMsg::Shutdown);
}

fn handle_execution_report(shared: &InitiatorShared, data: crate::fix::codec::ExecReportData) {
    let is_quote = data.cl_ord_id.is_empty() || data.exchange_id.starts_with("quote.");
    let id = if is_quote {
        0
    } else {
        match data.cl_ord_id.parse::<i32>() {
            Ok(n) => n,
            Err(_) => {
                shared.log.event("unrecognized ClOrdID in execution report");
                return;
            }
        }
    };
    let mut view = None;
    if !is_quote {
        let mut orders = shared.orders.lock().unwrap();
        let original = data
            .orig_cl_ord_id
            .as_ref()
            .and_then(|s| s.parse::<i32>().ok());
        if !orders.contains_key(&id) {
            if let Some(mut old) = original.and_then(|n| orders.get(&n).cloned()) {
                old.id = id;
                orders.insert(id, old);
            }
        }
        if let Some(record) = orders.get_mut(&id) {
            record.exchange_id = data.exchange_id.clone();
            record.remaining = data.remaining;
            record.price = data.price;
            record.quantity = data.quantity;
            record.state = data.state;
            view = Some(record.clone());
        }
        if let Some(original) = original.filter(|n| *n != id) {
            orders.remove(&original);
        }
    }
    if data.is_fill {
        shared.callback.lock().unwrap().on_fill(&FillView {
            is_quote,
            order_id: (!is_quote).then_some(id),
            exchange_id: data.exchange_id,
            symbol: data.symbol,
            side: data.side,
            price: data.last_price,
            quantity: data.last_quantity,
        });
    }
    if let Some(view) = view {
        shared.callback.lock().unwrap().on_order_status(&view);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sequence_message(seq: u64, kind: &str, extra: &[(u32, &str)]) -> frame::FixMessage {
        let mut fields = vec![(35, kind.into()), (34, seq.to_string())];
        fields.extend(extra.iter().map(|(tag, value)| (*tag, value.to_string())));
        frame::FixMessage {
            begin_string: "FIX.4.2".into(),
            fields,
            raw: String::new(),
        }
    }

    #[test]
    fn saturated_outbound_queue_closes_transport() {
        use std::io::Read;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let (tx, rx) =
            mpsc::channel_with_flag(1, Arc::new(std::sync::atomic::AtomicBool::new(false)));
        tx.send(OutMsg::Message {
            msg_type: "0",
            fields: vec![],
        })
        .unwrap();
        assert!(tx
            .send(OutMsg::Message {
                msg_type: "0",
                fields: vec![]
            })
            .is_err());
        let state = WriterState {
            stream,
            begin_string: "FIX.4.2".into(),
            sender_comp_id: "S".into(),
            target_comp_id: "T".into(),
            seq: 0,
            log: SessionLog::disabled(),
            store: None,
            wire_ids: None,
        };
        writer_loop(state, rx, Duration::from_secs(30), tx.failure_flag());
        assert_eq!(peer.read(&mut [0u8; 1]).unwrap(), 0);
    }

    #[test]
    fn direct_report_destination_overflow_does_not_block_the_other_party() {
        let mut engine = Engine::new();
        let instrument_id = engine.create_instrument("IBM");
        let (slow_tx, _slow_rx) =
            mpsc::channel_with_flag(1, Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let (fast_tx, fast_rx) = mpsc::channel();
        engine.register_session_sink("slow", FixReportSink(slow_tx.clone()));
        engine.register_session_sink("fast", FixReportSink(fast_tx.clone()));
        for (session, side) in [("slow", Side::Sell), ("fast", Side::Buy)] {
            engine
                .create_order(
                    session,
                    NewOrder {
                        id: 1,
                        instrument_id,
                        side,
                        order_type: OrderType::Limit,
                        price: Decimal::from(100),
                        quantity: Decimal::from(5),
                    },
                )
                .unwrap();
        }
        // Slow's New report filled its only slot; its Fill cannot be queued.
        // Fast still receives its Fill directly, without any report pump.
        assert!(slow_tx.failed());
        assert!(!fast_tx.failed());
        assert!(
            matches!(fast_rx.try_recv().unwrap(), OutMsg::Report(Report::Fill {
            order, last_quantity, ..
        }) if order.state == OrderState::Filled && last_quantity == Decimal::from(5))
        );
        assert!(engine.book("IBM").unwrap().bids.is_empty());
        assert!(engine.book("IBM").unwrap().asks.is_empty());
        assert_eq!(engine.statistics("IBM").unwrap().volume, Decimal::from(5));
    }

    #[test]
    fn final_logout_is_the_last_frame_even_if_more_output_was_queued() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let (tx, rx) = mpsc::channel();
        tx.send(OutMsg::LogoutAndShutdown { fields: vec![] })
            .unwrap();
        tx.send(OutMsg::Message {
            msg_type: "0",
            fields: vec![],
        })
        .unwrap();
        writer_loop(
            WriterState {
                stream,
                begin_string: "FIX.4.2".into(),
                sender_comp_id: "S".into(),
                target_comp_id: "T".into(),
                seq: 0,
                log: SessionLog::disabled(),
                store: None,
                wire_ids: None,
            },
            rx,
            Duration::from_secs(30),
            tx.failure_flag(),
        );
        let mut reader = frame::FrameReader::new(BufReader::new(peer));
        let logout = reader.read_buffered_message().unwrap().unwrap();
        assert_eq!(logout.msg_type(), Some("5"));
        assert_eq!(logout.seq(), Some(1));
        assert!(reader.read_buffered_message().unwrap().is_none());
    }

    #[test]
    fn gapfill_overlap_and_reset_mode_recover_without_replaying() {
        let mut state = SequenceState::new(5);
        assert!(matches!(
            state.classify(sequence_message(7, "0", &[]), 7).unwrap(),
            SequenceAction::Gap {
                request_from: Some(5)
            }
        ));
        let overlap = sequence_message(3, "4", &[(43, "Y"), (123, "Y"), (36, "7")]);
        assert!(matches!(
            state.classify(overlap.clone(), 3).unwrap(),
            SequenceAction::Ready(_)
        ));
        state.advance(&overlap, 3).unwrap();
        assert_eq!(state.take_ready().unwrap().seq(), Some(7));
        assert!(matches!(
            state
                .classify(sequence_message(3, "0", &[(43, "Y")]), 3)
                .unwrap(),
            SequenceAction::Duplicate
        ));
        assert!(state.classify(sequence_message(3, "0", &[]), 3).is_err());
        let reset = sequence_message(99, "4", &[(36, "10")]);
        assert!(matches!(
            state.classify(reset.clone(), 99).unwrap(),
            SequenceAction::Ready(_)
        ));
        state.advance(&reset, 99).unwrap();
        assert_eq!(state.expected, 10);
        assert!(state
            .advance(&sequence_message(10, "4", &[(36, "9")]), 10)
            .is_err());
    }

    #[test]
    fn test_client_admitted() {
        let dynamic = Admission::Dynamic;
        assert!(client_admitted(&dynamic, "ANYONE"));

        let declared = Admission::Declared(vec!["CLIENT".to_string(), "PLAYBACK".to_string()]);
        assert!(client_admitted(&declared, "CLIENT"));
        assert!(client_admitted(&declared, "PLAYBACK"));
        assert!(!client_admitted(&declared, "INTRUDER"));
        assert!(!client_admitted(&declared, ""));
    }

    #[test]
    fn test_peer_timeouts() {
        let (probe, close) = peer_timeouts(30);
        assert_eq!(probe, Duration::from_secs(36));
        assert_eq!(close, Duration::from_secs(72));
        // minimal heartbeat value stays sane
        let (probe, close) = peer_timeouts(1);
        assert_eq!(probe, Duration::from_millis(1200));
        assert_eq!(close, Duration::from_millis(2400));
    }
}
