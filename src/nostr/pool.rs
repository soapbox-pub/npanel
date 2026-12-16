//! A pool of relay connections.
//!
//! One task per relay URL owns its WebSocket. It connects when something is
//! asked of it, resends every live subscription after a reconnect, backs off
//! when the relay is down, and closes itself once nothing has been asked of it
//! for a while — so a relay removed from the settings is simply never asked
//! again and goes away on its own.
//!
//! A live subscription is what tells the gateway a site was just published,
//! and both ways it used to end went unnoticed, leaving deploys to wait for
//! the next resync: a relay that `CLOSED` it — too many subscriptions on the
//! connection, or a rate limit, after a reconnect resent everything at once —
//! had it dropped for good, and a connection that went quiet without closing
//! was waited on forever. So a live subscription a relay closes is asked for
//! again after a while, and a connection that hasn't said anything for a
//! minute is pinged, and given up on if it doesn't answer.
//!
//! A relay the admin didn't configure is one an author named, and is held to
//! the rule blob downloads follow: public addresses only. The check is made on
//! the addresses the connection is then opened to, not on a lookup of its own
//! that a rebinding name could answer differently.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use super::Event;
use crate::fields;
use crate::log::Logger;

/// How long a relay with nothing asked of it stays connected.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one of a relay's addresses gets before the next is tried. A
/// network that blackholes one family — IPv6 to some hosts, here and there —
/// lets a connection hang rather than fail, which would otherwise spend the
/// whole connect timeout on the first address.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// How long a connection may go without a word from the relay before it is
/// pinged, and then how long the relay has to answer before the connection is
/// given up on and made again.
#[cfg(not(test))]
const PING_AFTER: Duration = Duration::from_secs(60);
#[cfg(not(test))]
const PONG_WAIT: Duration = Duration::from_secs(20);
#[cfg(test)]
const PING_AFTER: Duration = Duration::from_millis(300);
#[cfg(test)]
const PONG_WAIT: Duration = Duration::from_millis(200);

/// How long before a live subscription a relay closed is asked for again, the
/// first time; it doubles each time the relay closes it again.
#[cfg(not(test))]
const RESUBSCRIBE_MIN: Duration = Duration::from_secs(15);
#[cfg(test)]
const RESUBSCRIBE_MIN: Duration = Duration::from_millis(200);
const RESUBSCRIBE_MAX: Duration = Duration::from_secs(10 * 60);

/// The largest message taken from a relay: room for a manifest at the
/// largest `max_site_files` anyone is likely to set.
const MAX_MESSAGE: usize = 16 << 20;

/// Bytes of events received and not yet handled, per query or subscription.
/// Any relay an author names can send as many events of theirs as it likes,
/// each signed and each matching, so what waits is bounded by size rather
/// than count; past this, events are dropped until the reader catches up.
const MAX_QUEUED_KIB: usize = 32 << 10;

/// How far ahead of this clock an event may be dated. Anything later would
/// stand as an address's newest version until that date came.
const MAX_FUTURE: i64 = 15 * 60;

/// A NIP-01 filter, as the subset npanel sends.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    pub ids: Vec<String>,
    pub kinds: Vec<i64>,
    pub authors: Vec<String>,
    /// `#d` values.
    pub d: Vec<String>,
    /// Values of other single-letter tags, by letter: `e` for `#e`.
    pub tags: BTreeMap<char, Vec<String>>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub limit: Option<u64>,
}

impl Filter {
    pub fn to_json(&self) -> Value {
        // A filter by id or by a tag other than `d` is narrow enough, and an
        // empty list of kinds or authors beside it would match nothing at
        // all. Otherwise they are always sent, so a filter missing them
        // matches nothing rather than every event a relay has.
        let mut filter = serde_json::Map::new();
        let narrow = !self.ids.is_empty() || !self.tags.is_empty();
        if !self.ids.is_empty() {
            filter.insert("ids".into(), json!(self.ids));
        }
        if !narrow || !self.kinds.is_empty() {
            filter.insert("kinds".into(), json!(self.kinds));
        }
        if !narrow || !self.authors.is_empty() {
            filter.insert("authors".into(), json!(self.authors));
        }
        if !self.d.is_empty() {
            filter.insert("#d".into(), json!(self.d));
        }
        for (letter, values) in &self.tags {
            filter.insert(format!("#{letter}"), json!(values));
        }
        if let Some(since) = self.since {
            filter.insert("since".into(), json!(since));
        }
        if let Some(until) = self.until {
            filter.insert("until".into(), json!(until));
        }
        if let Some(limit) = self.limit {
            filter.insert("limit".into(), json!(limit));
        }
        Value::Object(filter)
    }

    /// Whether an event is one this filter asked for. Relays are not trusted
    /// to have applied it.
    pub fn matches(&self, event: &Event) -> bool {
        (self.ids.is_empty() || self.ids.contains(&event.id))
            && (self.kinds.is_empty() || self.kinds.contains(&event.kind))
            && (self.authors.is_empty() || self.authors.contains(&event.pubkey))
            && (self.d.is_empty() || event.tag("d").is_some_and(|d| self.d.iter().any(|want| want == d)))
            && self.tags.iter().all(|(letter, values)| {
                let name = letter.to_string();
                event.tags.iter().any(|tag| tag.first() == Some(&name) && tag.get(1).is_some_and(|value| values.contains(value)))
            })
            && self.since.is_none_or(|since| event.created_at >= since)
            && self.until.is_none_or(|until| event.created_at <= until)
    }
}

/// What a relay said about one subscription.
#[derive(Debug)]
enum Reply {
    /// With its share of the queued-bytes budget, given back when dropped.
    Event(Event, OwnedSemaphorePermit),
    /// Stored events are done, or the relay gave up on the subscription, or
    /// never connected: either way nothing more is coming for a query.
    Done,
}

enum Command {
    /// `live` for a subscription that runs until it's closed, rather than a
    /// query that ends at EOSE.
    Subscribe { id: String, filters: Arc<Vec<Filter>>, replies: mpsc::Sender<Reply>, budget: Arc<Semaphore>, live: bool },
    Close { id: String },
}

#[derive(Clone)]
pub struct Pool {
    inner: Arc<PoolInner>,
}

/// Whether a relay URL is one the admin configured, and so may be on any
/// address. Asked at every connect, so a relay the admin removes is checked
/// from its next connection on.
pub type Trusted = Arc<dyn Fn(&str) -> bool + Send + Sync>;

struct PoolInner {
    relays: Mutex<HashMap<String, mpsc::UnboundedSender<Command>>>,
    trusted: Trusted,
    log: Logger,
}

impl Pool {
    pub fn new(trusted: Trusted, log: Logger) -> Pool {
        Pool { inner: Arc::new(PoolInner { relays: Mutex::new(HashMap::new()), trusted, log }) }
    }

    fn relay(&self, url: &str) -> mpsc::UnboundedSender<Command> {
        let mut relays = self.inner.relays.lock();
        if let Some(tx) = relays.get(url).filter(|tx| !tx.is_closed()) {
            return tx.clone();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        relays.insert(url.to_string(), tx.clone());
        let (inner, url) = (self.inner.clone(), url.to_string());
        tokio::spawn(async move {
            run_relay(url.clone(), rx, inner.trusted.clone(), inner.log).await;
            // A relay that went idle is forgotten, unless another connection
            // to it has taken its place: the URLs asked for are often a
            // stranger's choice, and would otherwise be kept for good.
            let mut relays = inner.relays.lock();
            if relays.get(&url).is_some_and(|tx| tx.is_closed()) {
                relays.remove(&url);
            }
        });
        tx
    }

    /// Collect the newest stored event for each address matching `filters`
    /// from `relays`, until each relay is done or `timeout` passes.
    ///
    /// Only the newest per address is kept as they arrive, since that is all
    /// anything asks for, and an author can otherwise have a relay of theirs
    /// send every version they ever signed.
    pub async fn query(&self, filters: Vec<Filter>, relays: &[String], timeout: Duration, cancel: &CancellationToken) -> Vec<Event> {
        let filters = Arc::new(filters);
        let budget = Arc::new(Semaphore::new(MAX_QUEUED_KIB));
        let (tx, mut rx) = mpsc::channel(1024);
        let id = crate::util::random_hex(8);

        let mut handles = Vec::new();
        for (index, url) in relays.iter().enumerate() {
            let relay = self.relay(url);
            let (relay_tx, mut relay_rx) = mpsc::channel(4096);
            let _ = relay.send(Command::Subscribe {
                id: format!("{id}{index}"),
                filters: filters.clone(),
                replies: relay_tx,
                budget: budget.clone(),
                live: false,
            });
            let tx = tx.clone();
            handles.push((relay, format!("{id}{index}")));
            tokio::spawn(async move {
                while let Some(reply) = relay_rx.recv().await {
                    let done = matches!(reply, Reply::Done);
                    if tx.send(reply).await.is_err() || done {
                        break;
                    }
                }
            });
        }
        drop(tx);

        let mut events: HashMap<(i64, String, String), Event> = HashMap::new();
        let mut done = 0;
        let deadline = Instant::now() + timeout;

        while done < relays.len() {
            tokio::select! {
                reply = rx.recv() => match reply {
                    Some(Reply::Event(event, _)) => {
                        if filters.iter().any(|f| f.matches(&event)) {
                            let address = (event.kind, event.pubkey.clone(), address_identifier(&event));
                            // The first seen wins a tie.
                            match events.get(&address) {
                                Some(kept) if kept.created_at >= event.created_at => {}
                                _ => {
                                    events.insert(address, event);
                                }
                            }
                        }
                    }
                    Some(Reply::Done) => done += 1,
                    None => break,
                },
                _ = tokio::time::sleep_until(deadline) => break,
                _ = cancel.cancelled() => break,
            }
        }

        for (relay, sub) in handles {
            let _ = relay.send(Command::Close { id: sub });
        }

        events.into_values().collect()
    }

    /// Stream events matching `filters` from `relays` until `cancel` fires,
    /// deduplicated across relays. Relays that drop are reconnected to, and
    /// asked again.
    pub fn subscribe(&self, filters: Vec<Filter>, relays: &[String], cancel: CancellationToken) -> mpsc::Receiver<Event> {
        let filters = Arc::new(filters);
        // One at a time: what waits for the reader waits in `replies`, where
        // the budget counts it.
        let (out, rx) = mpsc::channel(1);
        let (tx, mut replies) = mpsc::channel::<Reply>(4096);
        let budget = Arc::new(Semaphore::new(MAX_QUEUED_KIB));
        let id = crate::util::random_hex(8);

        let mut handles = Vec::new();
        for (index, url) in relays.iter().enumerate() {
            let relay = self.relay(url);
            let sub = format!("{id}{index}");
            let _ = relay.send(Command::Subscribe { id: sub.clone(), filters: filters.clone(), replies: tx.clone(), budget: budget.clone(), live: true });
            handles.push((relay, sub));
        }
        drop(tx);

        tokio::spawn(async move {
            let mut seen: HashSet<String> = HashSet::new();
            loop {
                tokio::select! {
                    reply = replies.recv() => match reply {
                        Some(Reply::Event(event, _permit)) => {
                            if !filters.iter().any(|f| f.matches(&event)) || !seen.insert(event.id.clone()) {
                                continue;
                            }
                            // Bounded, since a long-running subscription must not grow forever.
                            if seen.len() > 100_000 {
                                seen.clear();
                            }
                            if out.send(event).await.is_err() {
                                break;
                            }
                        }
                        Some(Reply::Done) => {}
                        None => break,
                    },
                    _ = cancel.cancelled() => break,
                }
            }
            for (relay, sub) in handles {
                let _ = relay.send(Command::Close { id: sub });
            }
        });

        rx
    }
}

struct Subscription {
    filters: Arc<Vec<Filter>>,
    replies: mpsc::Sender<Reply>,
    budget: Arc<Semaphore>,
    /// Whether it has been answered with EOSE on this connection, so a query
    /// isn't told it is done twice.
    done: bool,
    /// What becomes of it when it ends early: a live subscription is asked
    /// for again, a query is told it's done and forgotten.
    live: Option<Live>,
}

/// A live subscription's standing with a relay that may close it.
#[derive(Default)]
struct Live {
    /// When to ask again, after the relay closed it.
    resume_at: Option<Instant>,
    /// How long to wait after the next close.
    wait: Option<Duration>,
}

impl Subscription {
    fn new(filters: Arc<Vec<Filter>>, replies: mpsc::Sender<Reply>, budget: Arc<Semaphore>, live: bool) -> Subscription {
        Subscription { filters, replies, budget, done: false, live: live.then(Live::default) }
    }

    /// Tell a query nothing more is coming, once.
    fn finish(&mut self) {
        if !self.done {
            self.done = true;
            let _ = self.replies.try_send(Reply::Done);
        }
    }
}

/// What a relay's message meant for the connection.
#[derive(Debug, PartialEq)]
enum Handled {
    Nothing,
    /// A live subscription was closed by the relay, for this reason.
    LiveClosed { id: String, reason: String },
}

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// One relay's connection, for as long as anything is asked of it.
async fn run_relay(url: String, mut commands: mpsc::UnboundedReceiver<Command>, trusted: Trusted, log: Logger) {
    let mut subs: HashMap<String, Subscription> = HashMap::new();
    let mut socket: Option<Socket> = None;
    let mut backoff = BACKOFF_MIN;
    let mut retry_at: Option<Instant> = None;
    let mut idle_since = Instant::now();
    // When the relay last said anything, and whether it has been pinged since.
    let mut heard_at = Instant::now();
    let mut pinged = false;

    loop {
        // Connect when there is something to ask and no wait in force.
        if socket.is_none() && !subs.is_empty() && retry_at.is_none_or(|at| Instant::now() >= at) {
            match connect(&url, !trusted(&url)).await {
                Ok(mut ws) => {
                    backoff = BACKOFF_MIN;
                    retry_at = None;
                    heard_at = Instant::now();
                    pinged = false;
                    // Live subscriptions first: a relay that limits how many
                    // a connection may hold should refuse a query, not them.
                    let mut order: Vec<&String> = subs.keys().collect();
                    order.sort_by_key(|id| subs[*id].live.is_none());
                    let order: Vec<String> = order.into_iter().cloned().collect();
                    let mut ok = true;
                    for id in order {
                        let sub = subs.get_mut(&id).expect("listed above");
                        sub.done = false;
                        if let Some(live) = sub.live.as_mut() {
                            live.resume_at = None;
                        }
                        ok &= send_req(&mut ws, &id, &sub.filters).await;
                    }
                    if ok {
                        log.debug("relay_connected", fields! { "relay" => url.as_str() });
                        socket = Some(ws);
                    }
                }
                Err(error) => {
                    log.debug("relay_connect_failed", fields! { "relay" => url.as_str(), "err_msg" => error });
                    // Nothing is coming from this relay for now, so a query
                    // waiting on it should stop waiting.
                    end_queries(&mut subs);
                    retry_at = Some(Instant::now() + backoff);
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        }

        let idle_deadline = idle_since + IDLE_TIMEOUT;
        let retry = retry_at.unwrap_or(Instant::now() + Duration::from_secs(3600));
        let quiet_deadline = heard_at + if pinged { PING_AFTER + PONG_WAIT } else { PING_AFTER };
        let resume_at = subs.values().filter_map(|sub| sub.live.as_ref()?.resume_at).min();
        let mut lost = false;

        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::Subscribe { id, filters, replies, budget, live } => {
                        let mut sub = Subscription::new(filters, replies, budget, live);
                        if let Some(ws) = socket.as_mut() {
                            if !send_req(ws, &id, &sub.filters).await {
                                lost = true;
                            }
                        } else if retry_at.is_some() && !live {
                            // Down and waiting to retry: a query shouldn't wait
                            // too, and won't be asked again.
                            sub.finish();
                            continue;
                        }
                        subs.insert(id, sub);
                    }
                    Command::Close { id } => {
                        if subs.remove(&id).is_some() {
                            if let Some(ws) = socket.as_mut() {
                                let _ = ws.send(Message::Text(json!(["CLOSE", id]).to_string().into())).await;
                            }
                        }
                        if subs.is_empty() {
                            idle_since = Instant::now();
                        }
                    }
                }
            }
            message = next_message(&mut socket) => {
                heard_at = Instant::now();
                pinged = false;
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if let Handled::LiveClosed { id, reason } = handle_message(&text, &mut subs, Instant::now()) {
                            log.warn("relay_subscription_closed", fields! { "relay" => url.as_str(), "sub" => id, "reason" => reason });
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Some(ws) = socket.as_mut() {
                            let _ = ws.send(Message::Pong(payload)).await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => lost = true,
                    Some(Ok(_)) => {}
                }
            }
            _ = tokio::time::sleep_until(quiet_deadline), if socket.is_some() => {
                if pinged {
                    log.info("relay_unresponsive", fields! { "relay" => url.as_str(), "silent_s" => heard_at.elapsed().as_secs() });
                    lost = true;
                } else if let Some(ws) = socket.as_mut() {
                    pinged = true;
                    if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                        lost = true;
                    }
                }
            }
            _ = sleep_until_opt(resume_at), if socket.is_some() => {
                let now = Instant::now();
                if let Some(ws) = socket.as_mut() {
                    for (id, sub) in subs.iter_mut() {
                        let Some(live) = sub.live.as_mut() else { continue };
                        if live.resume_at.is_some_and(|at| at <= now) {
                            live.resume_at = None;
                            log.info("relay_subscription_resumed", fields! { "relay" => url.as_str(), "sub" => id.as_str() });
                            if !send_req(ws, id, &sub.filters).await {
                                lost = true;
                                break;
                            }
                        }
                    }
                }
            }
            // Only worth waking for with something to ask: a retry time in
            // the past would otherwise wake this loop, and spin it, until it
            // went idle.
            _ = sleep_until_opt(retry_at.map(|_| retry)), if !subs.is_empty() => {}
            _ = tokio::time::sleep_until(idle_deadline), if subs.is_empty() => {
                if let Some(mut ws) = socket.take() {
                    let _ = ws.close(None).await;
                }
                return;
            }
        }

        if lost {
            log.debug("relay_disconnected", fields! { "relay" => url.as_str() });
            if let Some(mut ws) = socket.take() {
                let _ = ws.close(None).await;
            }
            retry_at = Some(Instant::now() + backoff);
            backoff = (backoff * 2).min(BACKOFF_MAX);
            end_queries(&mut subs);
        }

        // Subscriptions whose reader went away are as good as closed.
        let before = subs.len();
        subs.retain(|_, sub| !sub.replies.is_closed());
        if before > 0 && subs.is_empty() {
            idle_since = Instant::now();
        }
    }

    if let Some(mut ws) = socket.take() {
        let _ = ws.close(None).await;
    }
}

/// The connection is gone: every query is told it's done and forgotten, since
/// asking again would only resend what it has stopped waiting for. Live
/// subscriptions stay, to be resent on the next connection.
fn end_queries(subs: &mut HashMap<String, Subscription>) {
    subs.retain(|_, sub| {
        if sub.live.is_some() {
            return true;
        }
        sub.finish();
        false
    });
}

async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn next_message(socket: &mut Option<Socket>) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
    match socket.as_mut() {
        Some(ws) => ws.next().await,
        None => std::future::pending().await,
    }
}

async fn connect(url: &str, public_only: bool) -> Result<Socket, String> {
    match tokio::time::timeout(CONNECT_TIMEOUT, open(url, public_only)).await {
        Ok(result) => result,
        Err(_) => Err("timed out".into()),
    }
}

/// Resolve a relay's name, connect to one of its addresses, and speak
/// WebSocket over that. The resolving is done here rather than left to the
/// WebSocket client so that the addresses checked are the ones dialed.
async fn open(url: &str, public_only: bool) -> Result<Socket, String> {
    let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
    let host = parsed.host_str().ok_or("no host")?;
    let port = parsed.port_or_known_default().ok_or("no port")?;

    let addresses = crate::net::resolve_all(host).await.map_err(|e| e.to_string())?;
    if public_only && !addresses.iter().copied().all(crate::net::is_public_address) {
        return Err(format!("{host} is not a public address"));
    }

    let mut last_error = String::from("no addresses");
    let mut stream = None;
    for address in interleave_families(addresses) {
        match tokio::time::timeout(ATTEMPT_TIMEOUT, tokio::net::TcpStream::connect((address, port))).await {
            Ok(Ok(connected)) => {
                stream = Some(connected);
                break;
            }
            Ok(Err(error)) => last_error = error.to_string(),
            Err(_) => last_error = format!("{address} timed out"),
        }
    }
    let stream = stream.ok_or(last_error)?;

    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let (ws, _) = tokio_tungstenite::client_async_tls_with_config(url, stream, Some(config), None).await.map_err(|e| e.to_string())?;
    Ok(ws)
}

/// Addresses in the resolver's order, but alternating between IPv6 and IPv4,
/// so the other family is the second thing tried rather than the last.
fn interleave_families(addresses: Vec<std::net::IpAddr>) -> Vec<std::net::IpAddr> {
    let Some(lead) = addresses.first().map(std::net::IpAddr::is_ipv6) else {
        return addresses;
    };
    let (first, other): (Vec<std::net::IpAddr>, Vec<std::net::IpAddr>) = addresses.iter().partition(|address| address.is_ipv6() == lead);
    let mut ordered = Vec::with_capacity(addresses.len());
    let (mut first, mut other) = (first.into_iter(), other.into_iter());
    loop {
        match (first.next(), other.next()) {
            (None, None) => return ordered,
            (a, b) => ordered.extend(a.into_iter().chain(b)),
        }
    }
}

async fn send_req(ws: &mut Socket, id: &str, filters: &[Filter]) -> bool {
    let mut req = vec![json!("REQ"), json!(id)];
    req.extend(filters.iter().map(Filter::to_json));
    ws.send(Message::Text(Value::Array(req).to_string().into())).await.is_ok()
}

fn handle_message(text: &str, subs: &mut HashMap<String, Subscription>, now: Instant) -> Handled {
    let Ok(Value::Array(message)) = serde_json::from_str::<Value>(text) else {
        return Handled::Nothing;
    };
    let kind = message.first().and_then(Value::as_str);
    let Some(sub_id) = message.get(1).and_then(Value::as_str) else {
        return Handled::Nothing;
    };
    let Some(sub) = subs.get_mut(sub_id) else {
        return Handled::Nothing;
    };

    match kind {
        Some("EVENT") => {
            let Some(event) = message.get(2).and_then(|e| serde_json::from_value::<Event>(e.clone()).ok()) else {
                return Handled::Nothing;
            };
            if event.created_at > crate::util::now() + MAX_FUTURE || !sub.filters.iter().any(|f| f.matches(&event)) || !event.verify() {
                return Handled::Nothing;
            }
            let kib = u32::try_from(text.len().div_ceil(1024)).unwrap_or(u32::MAX);
            let Ok(permit) = sub.budget.clone().try_acquire_many_owned(kib) else {
                return Handled::Nothing;
            };
            // A live subscription delivering again has earned a short wait
            // the next time it's closed.
            if let Some(live) = sub.live.as_mut() {
                live.wait = None;
            }
            let _ = sub.replies.try_send(Reply::Event(event, permit));
        }
        Some("EOSE") => sub.finish(),
        Some("CLOSED") => {
            let reason = message.get(2).and_then(Value::as_str).unwrap_or("").to_string();
            match sub.live.as_mut() {
                // Asked for again later rather than given up on: it's what
                // tells the gateway a site was published.
                Some(live) => {
                    let wait = live.wait.unwrap_or(RESUBSCRIBE_MIN);
                    live.resume_at = Some(now + wait);
                    live.wait = Some((wait * 2).min(RESUBSCRIBE_MAX));
                    return Handled::LiveClosed { id: sub_id.to_string(), reason };
                }
                None => {
                    sub.finish();
                    subs.remove(sub_id);
                }
            }
        }
        _ => {}
    }
    Handled::Nothing
}

/// What tells apart the versions of one address: a `d` tag for an
/// addressable kind, and nothing for a replaceable one, which has one per
/// author. Anything else is its own address.
fn address_identifier(event: &Event) -> String {
    match event.kind {
        30000..40000 => event.tag("d").unwrap_or("").to_string(),
        0 | 3 | 10000..20000 => String::new(),
        _ => event.id.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters() {
        let secret = "0000000000000000000000000000000000000000000000000000000000000001";
        let event = Event::sign(secret, 100, 35128, vec![vec!["d".into(), "docs".into()]], "");
        let filter = Filter { kinds: vec![35128], authors: vec![event.pubkey.clone()], d: vec!["docs".into()], since: Some(50), ..Default::default() };
        assert!(filter.matches(&event));
        assert!(!Filter { d: vec!["blog".into()], ..filter.clone() }.matches(&event));
        assert!(!Filter { since: Some(200), ..filter.clone() }.matches(&event));
        assert_eq!(filter.to_json(), json!({ "kinds": [35128], "authors": [event.pubkey], "#d": ["docs"], "since": 50 }));

        let by_id = Filter { ids: vec![event.id.clone()], ..Default::default() };
        assert!(by_id.matches(&event));
        assert!(!Filter { ids: vec!["0".repeat(64)], ..Default::default() }.matches(&event));
        assert_eq!(by_id.to_json(), json!({ "ids": [event.id] }));

        let tagged = Event::sign(secret, 100, 7, vec![vec!["e".into(), "a".repeat(64)]], "+");
        let reactions = Filter { kinds: vec![7], tags: BTreeMap::from([('e', vec!["a".repeat(64)])]), until: Some(100), ..Default::default() };
        assert!(reactions.matches(&tagged));
        assert!(!reactions.matches(&event));
        assert!(!Filter { until: Some(99), ..reactions.clone() }.matches(&tagged));
        assert_eq!(reactions.to_json(), json!({ "kinds": [7], "#e": ["a".repeat(64)], "until": 100 }));
    }

    #[test]
    fn refuses_future_events_and_spends_a_budget() {
        let secret = "0000000000000000000000000000000000000000000000000000000000000001";
        let (tx, mut rx) = mpsc::channel(16);
        let budget = Arc::new(Semaphore::new(1));
        let filters = Arc::new(vec![Filter::default()]);
        let mut subs = HashMap::from([("s".to_string(), Subscription::new(filters, tx, budget.clone(), false))]);
        let message = |event: &Event| json!(["EVENT", "s", event]).to_string();

        let future = Event::sign(secret, crate::util::now() + 3600, 15128, vec![], "");
        handle_message(&message(&future), &mut subs, Instant::now());
        assert!(rx.try_recv().is_err());

        let now = Event::sign(secret, crate::util::now(), 15128, vec![], "");
        handle_message(&message(&now), &mut subs, Instant::now());
        let received = rx.try_recv().unwrap();
        // The budget is spent until the event is handled.
        handle_message(&message(&Event::sign(secret, crate::util::now(), 10002, vec![], "")), &mut subs, Instant::now());
        assert!(rx.try_recv().is_err());
        drop(received);
        assert_eq!(budget.available_permits(), 1);
    }

    #[test]
    fn tries_the_other_address_family_second() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        let resolved = vec![ip("2600::1"), ip("2600::2"), ip("2600::3"), ip("1.1.1.1"), ip("1.0.0.1")];
        assert_eq!(interleave_families(resolved), [ip("2600::1"), ip("1.1.1.1"), ip("2600::2"), ip("1.0.0.1"), ip("2600::3")]);
        assert_eq!(interleave_families(vec![ip("1.1.1.1")]), [ip("1.1.1.1")]);
        assert!(interleave_families(vec![]).is_empty());
    }

    #[test]
    fn addresses() {
        let secret = "0000000000000000000000000000000000000000000000000000000000000001";
        let named = Event::sign(secret, 1, 35128, vec![vec!["d".into(), "docs".into()]], "");
        assert_eq!(address_identifier(&named), "docs");
        assert_eq!(address_identifier(&Event::sign(secret, 1, 10002, vec![], "")), "");
        let note = Event::sign(secret, 1, 1, vec![], "");
        assert_eq!(address_identifier(&note), note.id);
    }

    #[tokio::test]
    async fn a_dead_relay_does_not_hold_up_a_query() {
        let pool = Pool::new(Arc::new(|_: &str| true), Logger::new(crate::log::LogLevel::Error));
        let started = std::time::Instant::now();
        let events = pool
            .query(vec![Filter::default()], &["wss://127.0.0.1:1".into()], Duration::from_secs(10), &CancellationToken::new())
            .await;
        assert!(events.is_empty());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_relay_is_forgotten() {
        let pool = Pool::new(Arc::new(|_: &str| true), Logger::new(crate::log::LogLevel::Error));
        pool.query(vec![Filter::default()], &["wss://127.0.0.1:1".into()], Duration::from_secs(1), &CancellationToken::new()).await;
        assert_eq!(pool.inner.relays.lock().len(), 1);
        tokio::time::sleep(IDLE_TIMEOUT * 2).await;
        assert!(pool.inner.relays.lock().is_empty());
    }

    /// A relay on loopback that refuses the first live subscription it is
    /// sent, then serves what `events` holds to each REQ that follows, and
    /// stops answering anything, pings included, once `mute` is set.
    async fn fussy_relay(events: Vec<Event>, mute: Arc<std::sync::atomic::AtomicBool>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (reqs, connections) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let counted = connections.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                let (events, mute, reqs) = (events.clone(), mute.clone(), reqs.clone());
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else { return };
                    loop {
                        // Muted, it doesn't read at all: tungstenite answers a
                        // ping by itself as it reads one.
                        if mute.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            continue;
                        }
                        let message = match tokio::time::timeout(Duration::from_millis(20), ws.next()).await {
                            Err(_) => continue,
                            Ok(Some(Ok(message))) => message,
                            Ok(_) => break,
                        };
                        let Message::Text(text) = message else { continue };
                        let value: Value = serde_json::from_str(&text).unwrap();
                        if value[0] != "REQ" {
                            continue;
                        }
                        let id = value[1].as_str().unwrap().to_string();
                        if reqs.fetch_add(1, Ordering::SeqCst) == 0 {
                            let _ = ws.send(Message::Text(json!(["CLOSED", id, "error: too many subscriptions"]).to_string().into())).await;
                            continue;
                        }
                        for event in &events {
                            let _ = ws.send(Message::Text(json!(["EVENT", id, event]).to_string().into())).await;
                        }
                        let _ = ws.send(Message::Text(json!(["EOSE", id]).to_string().into())).await;
                    }
                });
            }
        });
        (url, connections)
    }

    #[tokio::test]
    async fn a_live_subscription_outlasts_a_relay_closing_it_and_going_quiet() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let secret = "0000000000000000000000000000000000000000000000000000000000000001";
        let event = Event::sign(secret, crate::util::now(), 35128, vec![vec!["d".into(), "docs".into()]], "");
        let mute = Arc::new(AtomicBool::new(false));
        let (url, connections) = fussy_relay(vec![event.clone()], mute.clone()).await;

        let pool = Pool::new(Arc::new(|_: &str| true), Logger::new(crate::log::LogLevel::Error));
        let cancel = CancellationToken::new();
        let mut events = pool.subscribe(vec![Filter::default()], std::slice::from_ref(&url), cancel.clone());

        // Closed at first, and asked for again.
        let got = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.expect("resubscribed after CLOSED");
        assert_eq!(got.map(|e| e.id), Some(event.id.clone()));
        assert_eq!(connections.load(Ordering::SeqCst), 1, "on the same connection");

        // A relay that stops answering, without closing, is pinged and then
        // left for a new connection.
        mute.store(true, Ordering::SeqCst);
        tokio::time::sleep(PING_AFTER + PONG_WAIT + Duration::from_millis(300)).await;
        mute.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while connections.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(connections.load(Ordering::SeqCst), 2, "reconnected to a relay that went quiet");
        cancel.cancel();
    }

    #[test]
    fn a_query_a_relay_closes_is_done_but_a_live_subscription_waits_longer_each_time() {
        let (tx, mut rx) = mpsc::channel(16);
        let budget = Arc::new(Semaphore::new(1024));
        let filters = Arc::new(vec![Filter::default()]);
        let mut subs = HashMap::from([
            ("q".to_string(), Subscription::new(filters.clone(), tx.clone(), budget.clone(), false)),
            ("l".to_string(), Subscription::new(filters, tx, budget, true)),
        ]);
        let now = Instant::now();
        let closed = |id: &str| json!(["CLOSED", id, "rate-limited: slow down"]).to_string();

        assert_eq!(handle_message(&closed("q"), &mut subs, now), Handled::Nothing);
        assert!(matches!(rx.try_recv(), Ok(Reply::Done)));
        assert!(!subs.contains_key("q"));

        let reply = handle_message(&closed("l"), &mut subs, now);
        assert_eq!(reply, Handled::LiveClosed { id: "l".into(), reason: "rate-limited: slow down".into() });
        assert!(rx.try_recv().is_err(), "nobody is told a live subscription ended");
        assert_eq!(subs["l"].live.as_ref().unwrap().resume_at, Some(now + RESUBSCRIBE_MIN));
        handle_message(&closed("l"), &mut subs, now);
        assert_eq!(subs["l"].live.as_ref().unwrap().resume_at, Some(now + RESUBSCRIBE_MIN * 2));
    }

    #[tokio::test]
    async fn an_untrusted_relay_must_be_public() {
        assert!(open("wss://127.0.0.1:1", true).await.unwrap_err().contains("not a public address"));
        assert!(open("wss://localhost:1", true).await.unwrap_err().contains("not a public address"));
    }
}
